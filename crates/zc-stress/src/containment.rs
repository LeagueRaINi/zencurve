// Replaces linux-corecycler src/corecycler/engine/containment.py (GPL-3.0-or-later); the CPU-list helpers are ported from it.
//! Kernel-enforced CPU containment for stress payloads (DESIGN.md I4).
//!
//! Upstream put each payload in a transient systemd scope (`systemd-run -p AllowedCPUs`,
//! then `setpriv --pdeathsig`). Here the runner owns a cgroup v2 subtree directly: one
//! child cgroup per lane under the test root with `cpuset.cpus` = exactly the lane's
//! CPUs. A cpuset is a boundary the payload cannot widen with `sched_setaffinity`.
//!
//! The payload joins its cgroup before it executes: the runner spawns the `zc-contain`
//! helper (see [`helper_main`]), which arms `PR_SET_PDEATHSIG`, writes its own pid into the
//! lane's `cgroup.procs` and then `exec`s the payload. No `pre_exec`, no unsafe code.
//! Teardown is `cgroup.kill`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Resource, Rlimit, Signal};
use zc_core::CpuId;

use crate::backend::{LaunchSpec, ReturnCode};

pub const DEFAULT_MOUNT: &str = "/sys/fs/cgroup";

/// Exit codes of the helper itself (the payload never ran), `env(1)` style.
pub const HELPER_CONTAINMENT_FAILED: i32 = 125;
pub const HELPER_EXEC_FAILED: i32 = 126;
pub const HELPER_NOT_FOUND: i32 = 127;
/// Prefix of every line the helper writes to stderr.
pub const HELPER_TAG: &str = "zc-contain:";

/// Keep at most this much of each output stream (the tail survives).
const CAPTURE_CAP: usize = 4 << 20;
const EMPTY_POLL: Duration = Duration::from_millis(10);

/// No kernel boundary can be established: launching uncontained is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("containment unavailable: {0}")]
pub struct ContainmentError(pub String);

fn fault(what: impl std::fmt::Display) -> ContainmentError {
    ContainmentError(what.to_string())
}

/// `"0,1,16"`: sorted, deduplicated, the form `cpuset.cpus` accepts.
pub fn cpu_list(cpus: &[CpuId]) -> String {
    let set: BTreeSet<u32> = cpus.iter().map(|c| c.0).collect();
    set.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

/// `"0-3,8"` -> {0,1,2,3,8}; unparsable parts are skipped (kernel files never hold any).
pub fn parse_cpu_ranges(text: &str) -> BTreeSet<u32> {
    let mut cpus = BTreeSet::new();
    for part in text
        .trim()
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        match part.split_once('-') {
            Some((lo, hi)) => {
                if let (Ok(lo), Ok(hi)) = (lo.parse::<u32>(), hi.parse::<u32>()) {
                    cpus.extend(lo..=hi);
                }
            }
            None => {
                if let Ok(cpu) = part.parse() {
                    cpus.insert(cpu);
                }
            }
        }
    }
    cpus
}

/// The runner's cgroup v2 subtree.
#[derive(Debug, Clone)]
pub struct Cgroups {
    mount: PathBuf,
    root: PathBuf,
}

impl Cgroups {
    /// `root` must lie under `mount` (the cgroup2 mount point).
    pub fn new(mount: impl Into<PathBuf>, root: impl Into<PathBuf>) -> Self {
        Self {
            mount: mount.into(),
            root: root.into(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn mount(&self) -> &Path {
        &self.mount
    }

    /// The root as `/proc/<pid>/cgroup` names it, e.g. `/zencurve.slice/zencurve-test`.
    pub fn root_rel(&self) -> Result<String, ContainmentError> {
        let rel = self.root.strip_prefix(&self.mount).map_err(|_| {
            fault(format!(
                "{} is not under {}",
                self.root.display(),
                self.mount.display()
            ))
        })?;
        let mut out = String::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(name) => {
                    out.push('/');
                    out.push_str(&name.to_string_lossy());
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(fault(format!(
                        "cgroup root {} is not a plain path",
                        self.root.display()
                    )));
                }
            }
        }
        if out.is_empty() {
            return Err(fault(
                "the cgroup root must not be the cgroup2 mount itself",
            ));
        }
        Ok(out)
    }

    /// Make the root usable: the cgroup2 mount offers cpuset, every ancestor delegates it,
    /// the root exists and delegates cpuset to its lanes.
    pub fn prepare(&self) -> Result<(), ContainmentError> {
        let rel = self.root_rel()?;
        let controllers =
            fs::read_to_string(self.mount.join("cgroup.controllers")).map_err(|e| {
                fault(format!(
                    "{} is not a cgroup2 mount ({e})",
                    self.mount.display()
                ))
            })?;
        if !controllers.split_whitespace().any(|c| c == "cpuset") {
            return Err(fault(format!(
                "the cgroup2 mount at {} offers no cpuset controller",
                self.mount.display()
            )));
        }
        let mut node = self.mount.clone();
        for name in rel.split('/').filter(|n| !n.is_empty()) {
            enable_cpuset(&node)?;
            node.push(name);
            create_dir(&node)?;
        }
        enable_cpuset(&node)
    }

    /// A lane cgroup holding exactly `cpus`. A leftover of the same name (a previous
    /// daemon died mid-test) is emptied first.
    pub fn lane(&self, name: &str, cpus: &[CpuId]) -> Result<LaneCgroup, ContainmentError> {
        if cpus.is_empty() {
            return Err(fault(format!("lane {name} has no CPUs")));
        }
        let dir = self.root.join(name);
        let rel = format!("{}/{name}", self.root_rel()?);
        let lane = LaneCgroup {
            dir,
            rel,
            cpus: cpus.iter().map(|c| c.0).collect(),
        };
        match fs::create_dir(&lane.dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                lane.kill()
                    .map_err(|e| fault(format!("emptying leftover {}: {e}", lane.dir.display())))?;
                if !lane.wait_empty(Duration::from_secs(2)) {
                    return Err(fault(format!(
                        "leftover processes in {} survive cgroup.kill",
                        lane.dir.display()
                    )));
                }
            }
            Err(e) => return Err(fault(format!("creating {}: {e}", lane.dir.display()))),
        }
        write_file(&lane.dir.join("cpuset.cpus"), &cpu_list(cpus))?;
        let mems = fs::read_to_string(self.root.join("cpuset.mems.effective")).map_err(|e| {
            fault(format!(
                "reading {}/cpuset.mems.effective: {e}",
                self.root.display()
            ))
        })?;
        if !mems.trim().is_empty() {
            write_file(&lane.dir.join("cpuset.mems"), mems.trim())?;
        }
        match lane.effective_cpus() {
            Some(effective) if effective == lane.cpus => Ok(lane),
            Some(effective) => Err(fault(format!(
                "{} grants CPUs {:?} instead of {:?}",
                lane.dir.display(),
                effective,
                lane.cpus
            ))),
            None => Err(fault(format!(
                "{}/cpuset.cpus.effective is unreadable",
                lane.dir.display()
            ))),
        }
    }
}

fn create_dir(path: &Path) -> Result<(), ContainmentError> {
    match fs::create_dir(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            Err(fault(format!("creating {}: {e}", path.display())))
        }
        Ok(()) | Err(_) => Ok(()),
    }
}

fn write_file(path: &Path, value: &str) -> Result<(), ContainmentError> {
    fs::write(path, value)
        .map_err(|e| fault(format!("writing {value:?} to {}: {e}", path.display())))
}

fn enable_cpuset(node: &Path) -> Result<(), ContainmentError> {
    let control = node.join("cgroup.subtree_control");
    let current = fs::read_to_string(&control)
        .map_err(|e| fault(format!("reading {}: {e}", control.display())))?;
    if current.split_whitespace().any(|c| c == "cpuset") {
        return Ok(());
    }
    write_file(&control, "+cpuset")
}

/// One lane's cgroup.
#[derive(Debug, Clone)]
pub struct LaneCgroup {
    dir: PathBuf,
    rel: String,
    cpus: BTreeSet<u32>,
}

impl LaneCgroup {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// As `/proc/<pid>/cgroup` names it.
    pub fn rel(&self) -> &str {
        &self.rel
    }

    pub fn cpus(&self) -> &BTreeSet<u32> {
        &self.cpus
    }

    /// Spawn `spec` inside this cgroup through the helper, in its own process group, with
    /// stdout/stderr captured.
    pub fn spawn(
        &self,
        helper: &ContainHelper,
        spec: &LaunchSpec,
        cwd: &Path,
    ) -> io::Result<Payload> {
        let mut cmd = Command::new(&helper.program);
        cmd.args(&helper.prefix_args)
            .arg(&self.dir)
            .arg(std::process::id().to_string())
            .arg("--")
            .arg(&spec.program)
            .args(&spec.args)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = cmd.spawn()?;
        let streams = (child.stdout.take(), child.stderr.take());
        let captured = match streams {
            (Some(out), Some(err)) => capture(out).and_then(|o| Ok((o, capture(err)?))),
            (None, _) | (_, None) => Err(io::Error::other("child pipes missing")),
        };
        match captured {
            Ok((stdout, stderr)) => Ok(Payload {
                child,
                rc: None,
                stdout: Stream::new(stdout),
                stderr: Stream::new(stderr),
            }),
            Err(e) => {
                // The payload may already be in the cgroup: take it down before reporting.
                let _ = self.kill();
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
        }
    }

    pub fn effective_cpus(&self) -> Option<BTreeSet<u32>> {
        fs::read_to_string(self.dir.join("cpuset.cpus.effective"))
            .ok()
            .map(|t| parse_cpu_ranges(&t))
    }

    /// Whether `pid` sits in this cgroup; `None` when its record is unreadable (gone).
    pub fn holds(&self, pid: u32, proc_root: &Path) -> Option<bool> {
        let text = fs::read_to_string(proc_root.join(pid.to_string()).join("cgroup")).ok()?;
        Some(crate::memory_budget::unified_cgroup_path(&text).as_deref() == Some(self.rel.as_str()))
    }

    /// SIGKILL everything in the cgroup.
    pub fn kill(&self) -> io::Result<()> {
        fs::write(self.dir.join("cgroup.kill"), "1")
    }

    /// Wait until no process is left; false on timeout.
    pub fn wait_empty(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let populated = fs::read_to_string(self.dir.join("cgroup.events"))
                .map(|t| t.lines().any(|l| l.trim() == "populated 1"))
                .unwrap_or(false);
            if !populated {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(EMPTY_POLL);
        }
    }

    /// Remove the (empty) cgroup.
    pub fn remove(&self) -> io::Result<()> {
        match fs::remove_dir(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// How to start the helper: a program plus leading arguments, e.g. the `zc-contain`
/// binary, or the daemon re-executing itself with a hidden subcommand that calls
/// [`helper_main`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainHelper {
    pub program: PathBuf,
    pub prefix_args: Vec<OsString>,
}

impl ContainHelper {
    pub fn new(program: impl Into<PathBuf>, prefix_args: Vec<OsString>) -> Self {
        Self {
            program: program.into(),
            prefix_args,
        }
    }

    /// `zc-contain` installed next to the running executable.
    pub fn next_to_current_exe() -> io::Result<Self> {
        let exe = std::env::current_exe()?;
        let dir = exe
            .parent()
            .ok_or_else(|| io::Error::other("executable has no directory"))?;
        Ok(Self::new(dir.join("zc-contain"), Vec::new()))
    }
}

/// The helper: `<lane-cgroup-dir> <parent-pid> -- <program> [args...]`.
///
/// Arms `PR_SET_PDEATHSIG` (SIGKILL) so the payload dies with the process that judges it,
/// disables core dumps (a crashing multi-GiB stressor must not fill the data partition),
/// joins the lane cgroup, then `exec`s the payload. Returns only on failure, with the exit
/// code to use; every failure is one stderr line starting with [`HELPER_TAG`].
pub fn helper_main(args: impl IntoIterator<Item = OsString>) -> i32 {
    let mut args = args.into_iter();
    let usage = || {
        eprintln!(
            "{HELPER_TAG} usage: zc-contain <cgroup-dir> <parent-pid> -- <program> [args...]"
        );
        HELPER_CONTAINMENT_FAILED
    };
    let (Some(dir), Some(parent), Some(sep), Some(program)) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return usage();
    };
    let Some(parent) = parent.to_str().and_then(|p| p.parse::<i32>().ok()) else {
        return usage();
    };
    if sep != "--" {
        return usage();
    }
    if let Err(e) = rustix::process::set_parent_process_death_signal(Some(Signal::KILL)) {
        eprintln!("{HELPER_TAG} cannot arm the parent-death signal: {e}");
        return HELPER_CONTAINMENT_FAILED;
    }
    // The parent may have died before the signal was armed.
    if rustix::process::getppid().map(Pid::as_raw_pid) != Some(parent) {
        eprintln!("{HELPER_TAG} parent {parent} is gone");
        return HELPER_CONTAINMENT_FAILED;
    }
    if let Err(e) = rustix::process::setrlimit(
        Resource::Core,
        Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    ) {
        eprintln!("{HELPER_TAG} cannot disable core dumps: {e}");
        return HELPER_CONTAINMENT_FAILED;
    }
    let procs = Path::new(&dir).join("cgroup.procs");
    if let Err(e) = fs::write(&procs, format!("{}\n", std::process::id())) {
        eprintln!(
            "{HELPER_TAG} cannot join cgroup {}: {e}",
            Path::new(&dir).display()
        );
        return HELPER_CONTAINMENT_FAILED;
    }
    let err = Command::new(&program).args(args).exec();
    eprintln!(
        "{HELPER_TAG} cannot execute {}: {err}",
        Path::new(&program).display()
    );
    if err.kind() == io::ErrorKind::NotFound {
        HELPER_NOT_FOUND
    } else {
        HELPER_EXEC_FAILED
    }
}

/// A spawned payload: the helper process, which became the payload at `exec`.
#[derive(Debug)]
pub struct Payload {
    child: Child,
    rc: Option<ReturnCode>,
    stdout: Stream,
    stderr: Stream,
}

/// One captured output stream: what arrived so far (its last [`CAPTURE_CAP`] bytes), and
/// what arrived since it was last read live.
#[derive(Debug)]
struct Stream {
    rx: Option<Receiver<Vec<u8>>>,
    all: Vec<u8>,
    fresh: Vec<u8>,
}

impl Stream {
    fn new(rx: Receiver<Vec<u8>>) -> Self {
        Self {
            rx: Some(rx),
            all: Vec::new(),
            fresh: Vec::new(),
        }
    }

    fn keep(&mut self, chunk: &[u8]) {
        for buf in [&mut self.all, &mut self.fresh] {
            buf.extend_from_slice(chunk);
            if buf.len() > 2 * CAPTURE_CAP {
                buf.drain(..buf.len() - CAPTURE_CAP);
            }
        }
    }

    /// Everything that already arrived.
    fn pull(&mut self) {
        while let Some(Ok(chunk)) = self.rx.as_ref().map(Receiver::try_recv) {
            self.keep(&chunk);
        }
    }

    /// The rest, once every writer has closed its end, waiting at most `timeout`.
    fn take(&mut self, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        while let Some(rx) = self.rx.as_ref() {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(chunk) => self.keep(&chunk),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    self.rx = None;
                }
            }
        }
        String::from_utf8_lossy(&std::mem::take(&mut self.all)).into_owned()
    }
}

/// Upstream's `returncode`: `-N` for a signal death.
pub fn return_code(status: ExitStatus) -> ReturnCode {
    match (status.code(), status.signal()) {
        (Some(code), _) => code,
        (None, Some(signal)) => -signal,
        (None, None) => i32::MIN,
    }
}

impl Payload {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The return code once the process has exited (reaped once, then cached).
    pub fn poll(&mut self) -> Option<ReturnCode> {
        if self.rc.is_none() {
            match self.child.try_wait() {
                Ok(Some(status)) => self.rc = Some(return_code(status)),
                Ok(None) => {}
                Err(e) => tracing::warn!("polling payload {}: {e}", self.child.id()),
            }
        }
        self.rc
    }

    /// Signal the payload's process group while its leader is unreaped (after reaping the
    /// pgid could be reused; the cgroup takes care of stragglers).
    pub fn signal_group(&mut self, signal: Signal) {
        if self.poll().is_some() {
            return;
        }
        let Some(pid) = i32::try_from(self.child.id()).ok().and_then(Pid::from_raw) else {
            return;
        };
        if let Err(e) = rustix::process::kill_process_group(pid, signal)
            && e != rustix::io::Errno::SRCH
        {
            tracing::warn!("signalling process group {}: {e}", pid.as_raw_pid());
        }
    }

    /// Wait up to `timeout` for the exit.
    pub fn wait_for(&mut self, timeout: Duration) -> Option<ReturnCode> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(rc) = self.poll() {
                return Some(rc);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(EMPTY_POLL);
        }
    }

    /// The captured output once every writer has closed its end, waiting at most
    /// `timeout` per stream. Taken once; later calls return empty strings.
    pub fn take_output(&mut self, timeout: Duration) -> (String, String) {
        (self.stdout.take(timeout), self.stderr.take(timeout))
    }

    /// The stdout that arrived since the last call (also after [`Self::take_output`], for
    /// the part that arrived last).
    pub fn new_stdout(&mut self) -> Vec<u8> {
        self.stdout.pull();
        std::mem::take(&mut self.stdout.fresh)
    }
}

/// Read `stream` to its end on a thread, handing each read on as it arrives; the channel
/// closes at the end.
fn capture(mut stream: impl Read + Send + 'static) -> io::Result<Receiver<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("zc-stress-capture".into())
        .spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx
                            .send(chunk.get(..n).unwrap_or_default().to_vec())
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        })?;
    Ok(rx)
}
