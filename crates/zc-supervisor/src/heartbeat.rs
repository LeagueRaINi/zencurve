//! Keeping an armed supervisor fed from a daemon thread, across device resets and
//! USB re-enumeration.

use crate::{Discovery, Power, Result, Supervisor, SupervisorError};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use tracing::{info, warn};
use zc_core::CancelFlag;
use zc_supervisor_proto::ErrorCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatConfig {
    /// Time between `HB`s.
    pub interval: Duration,
    /// `ARM` timeout: how long without a heartbeat before the cold cycle. Must outlast the
    /// warm recovery ladder (DESIGN.md I6: hardware watchdog 20 s or panic reboot 10 s,
    /// then POST and boot to the daemon), or the ESP cuts in on a reboot that would have
    /// recovered by itself.
    pub timeout: Duration,
    /// `ARM` boot grace: after a cold cycle, how long POST + boot may take to `HELLO`.
    /// AM5 memory training after a cold start can take minutes.
    pub boot_grace: Duration,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(5),
            timeout: Duration::from_secs(180),
            boot_grace: Duration::from_secs(300),
        }
    }
}

/// For the UI (`/api/status`) and the console.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HeartbeatStatus {
    pub connected: bool,
    pub path: Option<PathBuf>,
    pub fw_version: Option<String>,
    /// Power LED at the latest `HELLO`.
    pub power: Option<Power>,
    /// Last acknowledged sequence number.
    pub seq: u32,
    pub beats_ok: u64,
    pub last_ok: Option<SystemTime>,
    /// Latest failure; cleared by the next acknowledged beat.
    pub last_error: Option<String>,
}

/// An armed supervisor plus what it takes to re-find and re-arm it.
#[derive(Debug)]
pub struct Heartbeat {
    sup: Option<Supervisor>,
    /// Tried first on reconnect (same port after a device reset).
    path: PathBuf,
    discovery: Discovery,
    cfg: HeartbeatConfig,
    seq: u32,
    status: HeartbeatStatus,
}

impl Heartbeat {
    /// Arms `sup` and takes it over.
    pub fn arm(mut sup: Supervisor, discovery: Discovery, cfg: HeartbeatConfig) -> Result<Self> {
        sup.arm(cfg.timeout, cfg.boot_grace)?;
        let mut hb = Heartbeat {
            path: sup.path().to_owned(),
            sup: None,
            discovery,
            cfg,
            seq: 0,
            status: HeartbeatStatus::default(),
        };
        hb.adopt(sup);
        Ok(hb)
    }

    pub fn status(&self) -> &HeartbeatStatus {
        &self.status
    }

    /// One heartbeat. Re-arms a device that reset; reconnects (same path, then discovery)
    /// after a link failure. Failures are also recorded in [`Self::status`].
    pub fn beat(&mut self) -> Result<()> {
        let seq = self.seq.wrapping_add(1);
        match self.try_beat(seq) {
            Ok(()) => {
                self.seq = seq;
                self.status.seq = seq;
                self.status.beats_ok += 1;
                self.status.last_ok = Some(SystemTime::now());
                self.status.last_error = None;
                Ok(())
            }
            Err(e) => {
                if e.is_link_failure() && self.sup.take().is_some() {
                    warn!(error = %e, "supervisor link lost");
                    self.status.connected = false;
                }
                self.status.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    /// `DISARM` (clean shutdown or pause), reconnecting first if needed.
    pub fn disarm(&mut self) -> Result<()> {
        let result = self.connected().and_then(Supervisor::disarm);
        if let Err(e) = &result {
            self.status.last_error = Some(e.to_string());
        }
        result
    }

    /// Beats every `interval` until `stop`; `publish` sees the status after each beat.
    pub fn run(&mut self, stop: &CancelFlag, mut publish: impl FnMut(&HeartbeatStatus)) {
        while !stop.is_cancelled() {
            // Failures are in the status; the next beat retries.
            let _ = self.beat();
            publish(&self.status);
            let next = Instant::now() + self.cfg.interval;
            while !stop.is_cancelled() {
                let left = next.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(100)));
            }
        }
    }

    /// Runs [`Self::run`] on a new thread.
    pub fn spawn(self) -> Result<HeartbeatHandle> {
        let stop = CancelFlag::new();
        let status = Arc::new(Mutex::new(self.status.clone()));
        let thread = {
            let (stop, status) = (stop.clone(), Arc::clone(&status));
            let mut hb = self;
            std::thread::Builder::new()
                .name("zc-supervisor-hb".into())
                .spawn(move || {
                    hb.run(&stop, |s| {
                        *status.lock().unwrap_or_else(PoisonError::into_inner) = s.clone()
                    });
                    hb
                })
                .map_err(|e| SupervisorError::HeartbeatThread(e.to_string()))?
        };
        Ok(HeartbeatHandle {
            stop,
            status,
            thread,
        })
    }

    fn try_beat(&mut self, seq: u32) -> Result<()> {
        let (timeout, grace) = (self.cfg.timeout, self.cfg.boot_grace);
        let sup = self.connected()?;
        match sup.heartbeat(seq) {
            Err(SupervisorError::Rejected {
                code: ErrorCode::NotArmed,
                ..
            }) => {
                info!("supervisor lost its arming (device reset); re-arming");
                sup.arm(timeout, grace)?;
                sup.heartbeat(seq)
            }
            other => other,
        }
    }

    /// The live connection, reopening and re-arming if the link was lost.
    fn connected(&mut self) -> Result<&mut Supervisor> {
        if self.sup.is_none() {
            let mut sup = match Supervisor::open_with(&self.path, &self.discovery) {
                Ok(sup) => sup,
                Err(_) => {
                    Supervisor::connect_with(&self.discovery)?.ok_or(SupervisorError::NoDevice)?
                }
            };
            sup.arm(self.cfg.timeout, self.cfg.boot_grace)?;
            info!(path = %sup.path().display(), "supervisor reconnected and re-armed");
            self.path = sup.path().to_owned();
            self.adopt(sup);
        }
        self.sup.as_mut().ok_or(SupervisorError::NoDevice)
    }

    fn adopt(&mut self, sup: Supervisor) {
        self.status.connected = true;
        self.status.path = Some(sup.path().to_owned());
        self.status.fw_version = Some(sup.info().fw_version.clone());
        self.status.power = Some(sup.info().power);
        self.sup = Some(sup);
    }
}

/// A heartbeat running on its own thread.
#[derive(Debug)]
pub struct HeartbeatHandle {
    stop: CancelFlag,
    status: Arc<Mutex<HeartbeatStatus>>,
    thread: JoinHandle<Heartbeat>,
}

impl HeartbeatHandle {
    pub fn status(&self) -> HeartbeatStatus {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Stops beating and hands the heartbeat back (still armed: call
    /// [`Heartbeat::disarm`] for a clean stop, or drop it and let the device take over).
    pub fn stop(self) -> Result<Heartbeat> {
        self.stop.cancel();
        self.thread
            .join()
            .map_err(|_| SupervisorError::HeartbeatThread("panicked".into()))
    }
}
