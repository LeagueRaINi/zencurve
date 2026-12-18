// Ported from linux-corecycler src/corecycler/engine/backends/base.py (GPL-3.0-or-later).
//! Stress backends: how to configure, launch and judge one stress tool.
//!
//! A backend is stateless: every call gets the lane's work directory, so one instance can
//! serve several lanes at once.

pub mod mprime;
pub mod stressapptest;
pub mod ycruncher;
pub mod zencurve;

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use zc_core::{FftPreset, PowerPlan, StressMode, StressSpec};

use crate::coverage::PassTracker;

/// How a process ended, in upstream's `Popen.returncode` convention: `-N` = killed by
/// signal N, otherwise the exit code.
pub type ReturnCode = i32;

/// Return codes of a process the runner stopped itself: SIGKILL or SIGTERM, directly or as
/// a wrapper shell reports its child's death (128 + N).
pub const KILLED_BY_US_CODES: [ReturnCode; 4] = [-9, -15, 137, 143];

/// Signals that mean CPU instability (CO too aggressive). SIGILL/SIGFPE are included:
/// aggressive undervolting corrupts instruction decode and FPU results, so a worker dying
/// with them is instability, not a clean exit.
pub const CRASH_SIGNALS: [(i32, &str); 6] = [
    (4, "SIGILL"),
    (5, "SIGTRAP"),
    (6, "SIGABRT"),
    (7, "SIGBUS"),
    (8, "SIGFPE"),
    (11, "SIGSEGV"),
];

pub fn is_killed_by_us(rc: ReturnCode) -> bool {
    KILLED_BY_US_CODES.contains(&rc)
}

/// The instability signal behind `rc`: `-N` for a direct signal death, `128 + N` for a
/// wrapper that reports its child's death the shell way.
pub fn crash_signal(rc: ReturnCode) -> Option<(i32, &'static str)> {
    let signal = if rc < 0 {
        rc.checked_neg()?
    } else if rc > 128 {
        rc - 128
    } else {
        return None;
    };
    CRASH_SIGNALS.iter().find(|(n, _)| *n == signal).copied()
}

/// What a backend reads from a finished run.
#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Pass,
    /// The tool detected a wrong result.
    Computation(String),
    /// The tool died by an instability signal.
    Crashed {
        signal: i32,
        message: String,
    },
    /// The tool exited on its own with a status nothing explains (upstream error type
    /// "unknown", which the tuner counts as a failure).
    Exited {
        code: ReturnCode,
        message: String,
    },
    /// The tool could not produce a verdict (upstream "verdict unavailable"): an
    /// environment fault, never a stability verdict.
    Unavailable(String),
    /// The tool ran, and what it left behind cannot be judged (unreadable output, a
    /// stalled worker, an end without proof of a clean run): the step is retried without
    /// a verdict.
    Apparatus(String),
}

/// Per-lane tool configuration (upstream `StressConfig`; the custom FFT range is one pinned
/// size).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StressConfig {
    pub mode: StressMode,
    pub fft: FftPreset,
    /// mprime: minutes on each FFT size ([`StressSpec::torture_minutes`]).
    pub torture_minutes: u8,
    /// mprime: the one FFT size (K) to run instead of the preset's range.
    pub fft_pin_k: Option<u32>,
    /// Worker threads: the lane's logical CPUs.
    pub threads: usize,
    /// Memory per instance, for the tools that take a size.
    pub memory_mb: Option<u32>,
    /// The test's power plan (a backend may judge clocks by it).
    pub power_plan: PowerPlan,
}

impl StressConfig {
    /// `spec`'s settings for a lane of `threads` logical CPUs.
    pub fn of(
        spec: &StressSpec,
        threads: usize,
        memory_mb: Option<u32>,
        power_plan: PowerPlan,
    ) -> Self {
        Self {
            mode: spec.mode,
            fft: spec.fft,
            torture_minutes: spec.torture_minutes,
            fft_pin_k: spec.fft_pin_k,
            threads,
            memory_mb,
            power_plan,
        }
    }
}

/// A command line for the payload (the containment helper is prepended by the runner).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

pub trait StressBackend: Send + Sync + fmt::Debug {
    fn name(&self) -> &'static str;

    /// Prepare the work directory and config files before a launch.
    fn prepare(&self, work_dir: &Path, cfg: &StressConfig) -> io::Result<()> {
        let _ = cfg;
        std::fs::create_dir_all(work_dir)
    }

    /// Refuse the launch when the prepared state it depends on is unreadable: a tool
    /// launched against absent config falls back to its own defaults (mprime: one
    /// self-pinned worker per detected core).
    fn assert_prepared(&self, work_dir: &Path) -> io::Result<()> {
        let _ = work_dir;
        Ok(())
    }

    /// The payload command line, or why it cannot be built.
    fn command(&self, cfg: &StressConfig, work_dir: &Path) -> Result<LaunchSpec, String>;

    /// Judge a finished run from its output and return code.
    fn parse_output(&self, work_dir: &Path, stdout: &str, stderr: &str, rc: ReturnCode) -> Parsed;

    /// A computation error the tool reported mid-run without stopping (a results file it
    /// appends to while continuing).
    fn poll_errors(&self, work_dir: &Path) -> Option<String> {
        let _ = work_dir;
        None
    }

    /// Remove run files; `preserve_on_error` keeps diagnostics for post-mortem.
    fn cleanup(&self, work_dir: &Path, preserve_on_error: bool) {
        let _ = (work_dir, preserve_on_error);
    }

    /// Follows one run's progress through the tool's test set from its output; None for a
    /// tool without a pass notion.
    fn pass_tracker(&self) -> Option<Box<dyn PassTracker>> {
        None
    }
}

/// `binary` as a launchable program, or why not.
fn require_binary(name: &str, binary: &Path) -> Result<PathBuf, String> {
    if binary.is_file() {
        Ok(binary.to_path_buf())
    } else {
        Err(format!("{name} binary not found at {}", binary.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_codes_split_into_our_kills_crashes_and_plain_exits() {
        let cases: [(ReturnCode, bool, Option<i32>); 10] = [
            (-9, true, None),
            (-15, true, None),
            (137, true, None),
            (143, true, None),
            (-11, false, Some(11)),
            (139, false, Some(11)), // a wrapper shell reporting its child's SIGSEGV
            (-4, false, Some(4)),
            (132, false, Some(4)),
            (1, false, None),
            (i32::MIN, false, None),
        ];
        for (rc, ours, signal) in cases {
            assert_eq!(is_killed_by_us(rc), ours, "rc {rc}");
            assert_eq!(crash_signal(rc).map(|(n, _)| n), signal, "rc {rc}");
        }
    }
}
