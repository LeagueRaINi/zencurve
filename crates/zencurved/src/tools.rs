//! Stress tools: background fetch of the pinned downloads, status rows, readiness.

use std::net::ToSocketAddrs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;
use zc_stress::backend::stressapptest::DEFAULT_BINARY as STRESSAPPTEST;
use zc_stress::tools::pinned;
use zc_stress::{ToolStatus, Tools};

use crate::shared::Shared;

/// With the network up, a failed download is tried again after this, then after twice as
/// long each time, up to `RETRY_MAX`.
const RETRY_FIRST: Duration = Duration::from_secs(10);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// How often the fetcher looks for the network while there is none.
const NETWORK_POLL: Duration = Duration::from_secs(2);
/// `tools[].state` of a tool that is not installed while the fetcher waits for the
/// network.
const WAITING: &str = "waiting_for_network";

/// The fetcher has tools to download and no network to do it with.
static OFFLINE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize)]
pub struct ToolRow {
    pub name: String,
    pub version: String,
    pub state: &'static str,
    pub progress: Option<f64>,
    pub error: Option<String>,
}

fn row(name: &str, version: &str, status: &ToolStatus, offline: bool) -> ToolRow {
    let (state, progress, error) = match status {
        // Nothing failed and nothing is wrong with the tool: there is no network yet (the
        // daemon starts seconds before DHCP answers).
        ToolStatus::Missing | ToolStatus::Failed { .. } if offline => (WAITING, None, None),
        ToolStatus::Missing => ("missing", None, None),
        ToolStatus::Downloading { received, total } => (
            "downloading",
            total
                .filter(|t| *t > 0)
                .map(|t| (*received as f64 / t as f64).clamp(0.0, 1.0)),
            None,
        ),
        ToolStatus::Verifying | ToolStatus::Installing => ("downloading", Some(1.0), None),
        ToolStatus::Verified { .. } => ("verified", None, None),
        ToolStatus::Failed { reason } => ("failed", None, Some(reason.clone())),
    };
    ToolRow {
        name: name.to_owned(),
        version: version.to_owned(),
        state,
        progress,
        error,
    }
}

/// Every tool a session needs: the pinned downloads plus Debian's stressapptest.
pub fn rows(tools: &Tools) -> Vec<ToolRow> {
    let offline = OFFLINE.load(Ordering::SeqCst);
    let mut out: Vec<ToolRow> = pinned()
        .iter()
        .map(|spec| row(&spec.name, &spec.version, &tools.status(spec), offline))
        .collect();
    let sat = if Path::new(STRESSAPPTEST).is_file() {
        ToolStatus::Verified {
            path: STRESSAPPTEST.into(),
        }
    } else {
        ToolStatus::Missing
    };
    out.push(row("stressapptest", "system", &sat, false));
    out
}

/// `--simulate`: while this file exists in the data directory the simulated machine has
/// no network, as a real one in its first seconds (or with the cable out): the tools wait
/// for it and no session starts. Without it a simulated machine needs no tools.
const SIM_NO_NETWORK: &str = "sim-no-network";

/// The tools as the status shows them.
pub fn status_rows(shared: &Shared) -> Vec<ToolRow> {
    match &shared.tools {
        Some(tools) => rows(tools),
        None if shared.simulate && shared.data_dir.join(SIM_NO_NETWORK).exists() => pinned()
            .iter()
            .map(|spec| row(&spec.name, &spec.version, &ToolStatus::Missing, true))
            .collect(),
        None => Vec::new(),
    }
}

/// A tool is on its way: downloading, or waiting for the network to download it.
pub fn fetching(rows: &[ToolRow]) -> bool {
    rows.iter()
        .any(|r| r.state == "downloading" || r.state == WAITING)
}

/// `Err(reason)` unless every tool is verified.
pub fn ready(shared: &Shared) -> Result<(), String> {
    let missing: Vec<String> = status_rows(shared)
        .into_iter()
        .filter(|r| r.state != "verified")
        .map(|r| {
            let why = match r.state {
                // Where the archive goes for a machine without internet.
                WAITING => pinned()
                    .iter()
                    .find(|s| s.name == r.name)
                    .map_or_else(
                        || "waiting for the network".to_owned(),
                        |s| {
                            format!(
                                "no network to download it: on another PC, copy {} unchanged into the tools folder of the ZENCURVE drive, then start zencurve again",
                                s.file_name()
                            )
                        },
                    ),
                state => r.error.clone().unwrap_or_else(|| state.to_owned()),
            };
            format!("{} ({why})", r.name)
        })
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("stress tools not ready: {}", missing.join(", ")))
    }
}

/// `/proc/net/route` lists an IPv4 default route that is up.
fn ipv4_default_route(table: &str) -> bool {
    table.lines().skip(1).any(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        // Iface Destination Gateway Flags RefCnt Use Metric Mask …; flag 1 is RTF_UP.
        matches!(
            f.as_slice(),
            [_, "00000000", _, flags, _, _, _, "00000000", ..]
                if u32::from_str_radix(flags, 16).is_ok_and(|v| v & 1 != 0)
        )
    })
}

/// `/proc/net/ipv6_route` lists an IPv6 default route that leads somewhere (a host without
/// IPv6 has one too, on `lo`, flagged as a reject route).
fn ipv6_default_route(table: &str) -> bool {
    const RTF_UP: u32 = 0x1;
    const RTF_REJECT: u32 = 0x200;
    table.lines().any(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        // destination prefix-length source source-length next-hop metric refcnt use flags iface
        matches!(
            f.as_slice(),
            [dest, "00", _, _, _, _, _, _, flags, iface]
                if dest.bytes().all(|b| b == b'0')
                    && *iface != "lo"
                    && u32::from_str_radix(flags, 16)
                        .is_ok_and(|v| v & RTF_UP != 0 && v & RTF_REJECT == 0)
        )
    })
}

fn default_route() -> bool {
    let table = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    ipv4_default_route(&table("/proc/net/route"))
        || ipv6_default_route(&table("/proc/net/ipv6_route"))
}

/// The host of an `https://host[:port]/…` URL.
fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next()?;
    (!host.is_empty()).then_some(host)
}

/// The fetcher's surroundings (scripted in its test).
trait FetchEnv {
    /// Every tool is installed already: nothing to wait for.
    fn installed(&mut self) -> bool;
    /// A default route exists and the download hosts resolve.
    fn online(&mut self) -> bool;
    /// Verifies and downloads; false when a tool is still not there (it said why).
    fn fetch(&mut self) -> bool;
    /// Waits; false when the daemon is shutting down.
    fn pause(&mut self, d: Duration) -> bool;
}

/// Until every tool is verified: no attempt without a network (the daemon starts seconds
/// before DHCP answers; an attempt then is a warning and a `failed` tool for nothing),
/// and failures with a network are retried after 10 s, 20 s, 40 s, then every minute.
fn fetch_all(env: &mut dyn FetchEnv, offline: &AtomicBool) {
    let mut retry = RETRY_FIRST;
    loop {
        if !env.installed() && !env.online() {
            if !offline.swap(true, Ordering::SeqCst) {
                tracing::info!("stress tools: waiting for the network before downloading");
            }
            retry = RETRY_FIRST;
            if !env.pause(NETWORK_POLL) {
                return;
            }
            continue;
        }
        if offline.swap(false, Ordering::SeqCst) {
            tracing::info!("stress tools: the network is up");
        }
        if env.fetch() || !env.pause(retry) {
            return;
        }
        retry = (retry * 2).min(RETRY_MAX);
    }
}

struct Fetcher {
    shared: Arc<Shared>,
    tools: Arc<Tools>,
}

impl FetchEnv for Fetcher {
    fn installed(&mut self) -> bool {
        pinned()
            .iter()
            .all(|spec| matches!(self.tools.status(spec), ToolStatus::Verified { .. }))
    }

    fn online(&mut self) -> bool {
        // The route first: a resolver without one only times out.
        default_route()
            && pinned()
                .iter()
                .filter(|spec| !matches!(self.tools.status(spec), ToolStatus::Verified { .. }))
                .filter_map(|spec| url_host(&spec.url).map(str::to_owned))
                .all(|host| {
                    (host.as_str(), 443)
                        .to_socket_addrs()
                        .is_ok_and(|mut found| found.next().is_some())
                })
    }

    fn fetch(&mut self) -> bool {
        let mut all = true;
        for spec in pinned() {
            let had = matches!(self.tools.status(&spec), ToolStatus::Verified { .. });
            let mut progress = |_: &ToolStatus| self.shared.bump();
            match self.tools.ensure(&spec, &mut progress) {
                Ok(_) if had => {}
                Ok(_) => tracing::info!(
                    "{} {} was downloaded from {} and verified.",
                    spec.name,
                    spec.version,
                    spec.url
                ),
                Err(e) => {
                    tracing::warn!("fetching {} {}: {e}", spec.name, spec.version);
                    all = false;
                }
            }
        }
        self.shared.bump();
        all
    }

    fn pause(&mut self, d: Duration) -> bool {
        // The state shown may just have changed (waiting, failed).
        self.shared.bump();
        let until = std::time::Instant::now() + d;
        while !self.shared.shutdown.is_cancelled() {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(Duration::from_millis(200)));
        }
        false
    }
}

/// The tools an earlier start installed (downloaded or from the ZENCURVE drive).
fn log_installed(tools: &Tools) {
    for spec in pinned() {
        if let ToolStatus::Verified { path } = tools.status(&spec) {
            tracing::info!(
                "{} {} is installed in {} from an earlier start.",
                spec.name,
                spec.version,
                path.display()
            );
        }
    }
}

/// Fetches and verifies the pinned tools in the background (`fetch_all`).
pub fn spawn_fetcher(shared: Arc<Shared>, tools: Arc<Tools>) {
    let spawned = std::thread::Builder::new()
        .name("tools".into())
        .spawn(move || {
            // Before any download: the official archives on the ZENCURVE drive.
            log_installed(&tools);
            crate::exchange::install_tools(&shared, &tools);
            let mut fetcher = Fetcher { shared, tools };
            fetch_all(&mut fetcher, &OFFLINE);
            fetcher.shared.bump();
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the tool fetcher: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A boot as the first real one went: no network for a while, then the network with a
    /// download server that fails a few times.
    struct Boot {
        offline_polls: u32,
        failures: u32,
        fetches_offline: u32,
        fetches: u32,
        pauses: Vec<Duration>,
    }

    impl FetchEnv for Boot {
        fn installed(&mut self) -> bool {
            false
        }
        fn online(&mut self) -> bool {
            self.offline_polls = self.offline_polls.saturating_sub(1);
            self.offline_polls == 0
        }
        fn fetch(&mut self) -> bool {
            self.fetches += 1;
            self.failures = self.failures.saturating_sub(1);
            self.failures == 0
        }
        fn pause(&mut self, d: Duration) -> bool {
            if self.offline_polls > 0 {
                // Still offline at this pause: an attempt before it would have failed.
                self.fetches_offline += self.fetches;
            }
            self.pauses.push(d);
            true
        }
    }

    /// The first boot's bug: the fetcher tried 0.1 s after the daemon started, 7 s before
    /// DHCP, and showed two failed tools for a minute. It must not try without a network,
    /// and with one it retries soon, not a minute later.
    #[test]
    fn the_fetcher_waits_for_the_network_and_then_backs_off() {
        let mut boot = Boot {
            offline_polls: 4,
            failures: 6,
            fetches_offline: 0,
            fetches: 0,
            pauses: Vec::new(),
        };
        let offline = AtomicBool::new(false);
        fetch_all(&mut boot, &offline);
        assert_eq!(boot.fetches_offline, 0, "a download was tried offline");
        assert!(!offline.load(Ordering::SeqCst), "still shown as waiting");
        let secs: Vec<u64> = boot.pauses.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [2, 2, 2, 10, 20, 40, 60, 60]);
    }

    /// The route tables as the kernel prints them (a wrong column here and the fetcher
    /// waits for ever on a connected machine).
    #[test]
    fn a_default_route_is_found_in_the_kernel_tables() {
        let v4 = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                  eth0\t00C014AC\t00000000\t0001\t0\t0\t0\t00F0FFFF\t0\t0\t0\n";
        assert!(!ipv4_default_route(v4), "a link route is no default route");
        let with_default =
            format!("{v4}eth0\t00000000\t01C014AC\t0003\t0\t0\t0\t00000000\t0\t0\t0\n");
        assert!(ipv4_default_route(&with_default));

        let zero = "0".repeat(32);
        let no_v6 =
            format!("{zero} 00 {zero} 00 {zero} ffffffff 00000001 00000000 00200200       lo\n");
        assert!(
            !ipv6_default_route(&no_v6),
            "the reject route of a host without IPv6"
        );
        let v6 = format!(
            "{no_v6}{zero} 00 {zero} 00 fe800000000000000000000000000001 00000400 00000002 00000000 00450003     eth0\n"
        );
        assert!(ipv6_default_route(&v6));
        assert_eq!(
            url_host("https://github.com/Mysticial/y-cruncher/releases/x.tar.xz"),
            Some("github.com")
        );
    }
}
