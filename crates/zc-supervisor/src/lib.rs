//! ESP32-S3 supervisor client (DESIGN.md §7): device discovery, the line protocol over a
//! raw tty, and a heartbeat helper for a daemon thread.
//!
//! The wire format and the device's state machine live in `zc-supervisor-proto`, shared
//! with the firmware; this crate is the Linux side.

mod discovery;
mod heartbeat;
mod port;

pub use discovery::{Discovery, ESPRESSIF_VID};
pub use heartbeat::{Heartbeat, HeartbeatConfig, HeartbeatHandle, HeartbeatStatus};
pub use zc_supervisor_proto::{Cause, ErrorCode, LastAction, Outcome, Power, Stamp};

use port::Port;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use tracing::debug;
use zc_supervisor_proto::{Request, Response, arm_seconds_valid};

/// Sent in `HELLO`.
pub const HOST_VERSION: &str = concat!("zencurve/", env!("CARGO_PKG_VERSION"));

/// How long a request may wait for its reply.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    #[error("supervisor {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("supervisor {path}: no reply to `{request}` within {timeout:?}")]
    Timeout {
        path: PathBuf,
        request: String,
        timeout: Duration,
    },
    #[error("supervisor {path}: `{request}` rejected: {code}")]
    Rejected {
        path: PathBuf,
        request: String,
        code: ErrorCode,
    },
    #[error("supervisor: {0}")]
    InvalidArgument(String),
    /// The tty is not (or no longer) an Espressif USB device. Nothing was sent to it.
    #[error(
        "supervisor {path}: not an Espressif USB device ({}), left alone",
        match .vendor {
            Some(vid) => format!("vendor {vid:04x}"),
            None => "no USB vendor id".to_owned(),
        }
    )]
    NotEspressif { path: PathBuf, vendor: Option<u16> },
    #[error("supervisor: no device found")]
    NoDevice,
    #[error("supervisor heartbeat thread: {0}")]
    HeartbeatThread(String),
}

impl SupervisorError {
    /// The link itself failed (unplugged, reset, silent): reopen before the next request.
    pub fn is_link_failure(&self) -> bool {
        match self {
            SupervisorError::Io { .. }
            | SupervisorError::Timeout { .. }
            | SupervisorError::NotEspressif { .. }
            | SupervisorError::NoDevice => true,
            SupervisorError::Rejected { .. }
            | SupervisorError::InvalidArgument(_)
            | SupervisorError::HeartbeatThread(_) => false,
        }
    }
}

pub type Result<T, E = SupervisorError> = std::result::Result<T, E>;

/// What `HELLO` reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub fw_version: String,
    /// The PC's power LED as the device sees it. With the PC obviously running (we are
    /// talking to it), `Off` means the LED sense is miswired: cycle confirmation and the
    /// `LAST` outcome are then meaningless.
    pub power: Power,
}

/// An open, answering supervisor.
#[derive(Debug)]
pub struct Supervisor {
    port: Port,
    path: PathBuf,
    info: DeviceInfo,
    reply_timeout: Duration,
}

impl Supervisor {
    /// Finds the device on this system. `Ok(None)`: no supervisor attached (it is
    /// optional). Candidates that fail to open or do not answer `HELLO` are skipped.
    pub fn connect() -> Result<Option<Supervisor>> {
        Self::connect_with(&Discovery::system())
    }

    pub fn connect_with(discovery: &Discovery) -> Result<Option<Supervisor>> {
        let candidates = discovery
            .candidates()
            .map_err(|source| SupervisorError::Io {
                path: discovery.dev_dir.clone(),
                source,
            })?;
        for path in candidates {
            match Self::open_checked(&path, discovery, discovery.probe_timeout) {
                Ok(sup) => return Ok(Some(sup)),
                Err(e) => debug!(path = %path.display(), error = %e, "not a supervisor"),
            }
        }
        Ok(None)
    }

    /// Opens a known tty and says `HELLO`, if it is an Espressif USB device right now:
    /// a remembered `ttyACMn` name may have been taken by something else, which gets
    /// [`SupervisorError::NotEspressif`] and not a single byte.
    pub fn open(path: &Path) -> Result<Supervisor> {
        Self::open_with(path, &Discovery::system())
    }

    /// [`Self::open`] with the USB metadata looked up in `discovery`'s sysfs tree.
    pub fn open_with(path: &Path, discovery: &Discovery) -> Result<Supervisor> {
        Self::open_checked(path, discovery, REPLY_TIMEOUT)
    }

    /// The only way to a [`Port`]: every open passes the vendor check.
    fn open_checked(
        path: &Path,
        discovery: &Discovery,
        probe_timeout: Duration,
    ) -> Result<Supervisor> {
        let check = || match discovery.vendor_of(path) {
            Some(ESPRESSIF_VID) => Ok(()),
            vendor => Err(SupervisorError::NotEspressif {
                path: path.to_owned(),
                vendor,
            }),
        };
        check()?;
        let port = Port::open(path).map_err(|source| SupervisorError::Io {
            path: path.to_owned(),
            source,
        })?;
        // Again with the tty held open: the name may have changed hands in between.
        check()?;
        let mut sup = Supervisor {
            port,
            path: path.to_owned(),
            info: DeviceInfo {
                fw_version: String::new(),
                power: Power::Off,
            },
            reply_timeout: probe_timeout,
        };
        sup.hello()?;
        sup.reply_timeout = REPLY_TIMEOUT;
        Ok(sup)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// From the latest `HELLO`.
    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    /// `HELLO`: session start; also hands the device the wall clock so `LAST` is stamped
    /// in Unix time. Counts as a sign of life (ends a boot grace).
    pub fn hello(&mut self) -> Result<DeviceInfo> {
        let unix_time = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs());
        let request = Request::Hello {
            host_version: HOST_VERSION,
            unix_time,
        };
        let info = self.transact(&request, |r| match r {
            Response::Hello { fw_version, power } => Some(DeviceInfo {
                fw_version: fw_version.to_owned(),
                power,
            }),
            Response::Ok | Response::Beat { .. } | Response::Last(_) | Response::Err(_) => None,
        })?;
        self.info = info.clone();
        Ok(info)
    }

    /// `ARM`: without a heartbeat for `timeout`, cold-cycle the PC; after a cycle, wait
    /// `boot_grace` for `HELLO`, else cycle again (at most 3 in a row, then leave it off).
    /// Durations round up to whole seconds, 1 s .. 7 days.
    pub fn arm(&mut self, timeout: Duration, boot_grace: Duration) -> Result<()> {
        let request = Request::Arm {
            timeout_s: arm_seconds(timeout)?,
            boot_grace_s: arm_seconds(boot_grace)?,
        };
        self.transact(&request, expect_ok)
    }

    /// `HB <seq>`; the reply must echo `seq`. A device that is not armed (it reset)
    /// answers [`ErrorCode::NotArmed`].
    pub fn heartbeat(&mut self, seq: u32) -> Result<()> {
        self.transact(&Request::Heartbeat { seq }, |r| match r {
            Response::Beat { seq: echoed } if echoed == seq => Some(()),
            Response::Beat { .. }
            | Response::Hello { .. }
            | Response::Ok
            | Response::Last(_)
            | Response::Err(_) => None,
        })
    }

    /// `DISARM`: stop supervising (clean shutdown, pause).
    pub fn disarm(&mut self) -> Result<()> {
        self.transact(&Request::Disarm, expect_ok)
    }

    /// `CYCLE`: cold power cycle now. This PC goes down about a second after the reply.
    pub fn cycle(&mut self) -> Result<()> {
        self.transact(&Request::Cycle, expect_ok)
    }

    /// `LAST`: the device's last power action, for crash evidence.
    pub fn last(&mut self) -> Result<Option<LastAction>> {
        self.transact(&Request::Last, |r| match r {
            Response::Last(last) => Some(last),
            Response::Hello { .. } | Response::Ok | Response::Beat { .. } | Response::Err(_) => {
                None
            }
        })
    }

    /// Sends `request` and returns the first reply `pick` accepts. Stale lines (a late
    /// reply to an earlier request, ROM boot messages) are skipped; `ERR` fails at once.
    fn transact<T>(
        &mut self,
        request: &Request<'_>,
        mut pick: impl FnMut(Response<'_>) -> Option<T>,
    ) -> Result<T> {
        let io_err = |source| SupervisorError::Io {
            path: self.path.clone(),
            source,
        };
        let deadline = Instant::now() + self.reply_timeout;
        let line = format!("{request}\n");
        self.port.discard_input().map_err(io_err)?;
        self.port
            .write_all(line.as_bytes(), deadline)
            .map_err(io_err)?;
        loop {
            let Some(reply) = self.port.read_line(deadline).map_err(io_err)? else {
                return Err(SupervisorError::Timeout {
                    path: self.path.clone(),
                    request: request.to_string(),
                    timeout: self.reply_timeout,
                });
            };
            match Response::parse(&reply) {
                Ok(Response::Err(code)) => {
                    return Err(SupervisorError::Rejected {
                        path: self.path.clone(),
                        request: request.to_string(),
                        code,
                    });
                }
                Ok(response) => match pick(response) {
                    Some(value) => return Ok(value),
                    None => debug!(reply, %request, "skipping stale reply"),
                },
                Err(_) => debug!(reply, %request, "skipping non-protocol line"),
            }
        }
    }
}

/// The device's last action as crash evidence. Only Unix stamps are wall-clock times; an
/// uptime stamp cannot be placed in time (`at: None`). Cause and outcome keep their wire
/// tokens, so an interrupted cycle stays visible as `in-progress`.
pub fn cold_cycle(last: &LastAction) -> zc_core::ColdCycle {
    let at = match last.at {
        Stamp::Unix(secs) => Some(zc_core::UnixMillis(secs.saturating_mul(1000))),
        Stamp::Uptime(_) => None,
    };
    zc_core::ColdCycle {
        at,
        cause: last.cause.as_str().to_owned(),
        outcome: last.outcome.as_str().to_owned(),
    }
}

fn expect_ok(r: Response<'_>) -> Option<()> {
    match r {
        Response::Ok => Some(()),
        Response::Hello { .. } | Response::Beat { .. } | Response::Last(_) | Response::Err(_) => {
            None
        }
    }
}

fn arm_seconds(d: Duration) -> Result<u32> {
    let secs = d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0));
    u32::try_from(secs)
        .ok()
        .filter(|&s| arm_seconds_valid(s))
        .ok_or_else(|| {
            SupervisorError::InvalidArgument(format!("ARM duration {d:?} outside 1 s ..= 7 days"))
        })
}
