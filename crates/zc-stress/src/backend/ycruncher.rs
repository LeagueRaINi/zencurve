// Ported from linux-corecycler src/corecycler/engine/backends/ycruncher.py (GPL-3.0-or-later).
//! y-cruncher component stress tester.
//!
//! Deviation from upstream: the per-microarchitecture binary is executed directly instead
//! of the `y-cruncher` launcher. The 0.8.7.9547 launcher runs its worker through `sh -c`
//! and exits 0 when the worker dies by SIGSEGV/SIGILL (observed in WSL on a 7700X), which
//! would turn every crash into "exited on its own". The binary is the one the launcher's
//! own `Binaries/Tuning.txt` recommends per generation (the launcher auto-selected
//! "22-ZN4 ~ Kizuna" on the 7700X).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use zc_core::{CoverageReport, Generation, StressMode};

use super::{
    LaunchSpec, Parsed, ReturnCode, StressBackend, StressConfig, crash_signal, is_killed_by_us,
    require_binary,
};
use crate::coverage::PassTracker;

const HEADLESS_FLAGS: [&str; 3] = ["skip-warnings", "pause:-2", "status:none"];
const DEFAULT_MEMORY_MIB: u32 = 1024;
const PER_TEST_SECONDS: u32 = 30;

/// Which component tests run: y-cruncher has no instruction-set switch (the binary fixes
/// it), so the mode picks the algorithms. Empty = all (y-cruncher's default).
pub fn algorithms(mode: StressMode) -> &'static [&'static str] {
    match mode {
        StressMode::Sse => &["BKT"],
        StressMode::Avx => &["BKT", "BBP", "SFTv4", "SNT", "SVT"],
        StressMode::Avx2 | StressMode::Avx512 => &[],
    }
}

/// The binary `Binaries/Tuning.txt` recommends: Zen2 and Zen3 share Kagari.
pub fn binary_name(generation: Generation) -> &'static str {
    match generation {
        Generation::Zen3 => "19-ZN2 ~ Kagari",
        Generation::Zen4 => "22-ZN4 ~ Kizuna",
        Generation::Zen5 => "24-ZN5 ~ Komari",
    }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant pattern compiles")
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| re(r"\x1b\[[0-9;]*m"));
/// y-cruncher pins one thread per logical core of the whole machine and ignores the
/// cgroup cpuset; every pin outside the lane prints this line. It is not a test failure
/// (upstream's `\bFAIL(?:ED)?\b` pattern would match it).
static AFFINITY_NOISE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?m)^Failed to set core affinity to core: \d+\s*$"));
static ENCOUNTERED: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)Error\(s\) encountered"));
static COEFFICIENT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)Coefficient is too large"));
static INVALID_PARAMETER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)Invalid Parameter[^\n]*"));
/// The machine, not the core: memory it could not get, a binary for another CPU.
static ENVIRONMENT: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)Memory Allocation Failed[^\n]*|Allocation Error[^\n]*|not built to run on the processor[^\n]*",
    )
});
static FAIL_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bFAIL(?:ED)?\b"));
static ERROR_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bError\b"));
static CHECKING_AFTER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^\s+Checking"));
/// `Iteration: 1  Total Elapsed Time: 41.548 seconds  ( 0.692 minutes )`: the loop over
/// every enabled component test starts again (0.8.7, measured).
static ITERATION: LazyLock<Regex> = LazyLock::new(|| re(r"^Iteration:\s*(\d+)\b"));
/// `Running SFTv4: Passed  Test Speed: ...`, printed when the test ends.
static RUNNING: LazyLock<Regex> = LazyLock::new(|| re(r"^Running (\S+):\s*(\S*)"));

/// One full loop over y-cruncher's enabled component tests, read from its stdout: the
/// `Iteration:` line after the first. `last_unit` is the last test that reported (a test
/// prints its line when it ends, so the one running when the run stopped is not named).
#[derive(Debug, Default)]
pub struct YCruncherPasses {
    loops: u64,
    tests: Vec<String>,
    last: Option<String>,
}

impl PassTracker for YCruncherPasses {
    fn line(&mut self, line: &str) {
        let line = ANSI.replace_all(line, "");
        let line = line.trim();
        if let Some(n) = ITERATION
            .captures(line)
            .and_then(|c| c.get(1)?.as_str().parse::<u64>().ok())
        {
            self.loops = self.loops.max(n);
        } else if let Some(c) = RUNNING.captures(line) {
            let Some(tag) = c.get(1).map(|m| m.as_str().to_string()) else {
                return;
            };
            if c.get(2).is_some_and(|m| m.as_str() == "Passed") && !self.tests.contains(&tag) {
                self.tests.push(tag.clone());
            }
            self.last = Some(tag);
        }
    }

    fn full_pass(&self) -> bool {
        self.loops >= 1
    }

    fn report(&self) -> CoverageReport {
        CoverageReport {
            units_done: self.tests.clone(),
            full_pass: self.full_pass(),
            last_unit: self.last.clone(),
        }
    }
}

/// Upstream `(?<!Stop on )\bError\b(?!\s+Checking)`: a bare "Error" that is not the
/// "Stop on Error" option line nor an "Error Checking" label.
fn bare_error(text: &str) -> Option<&str> {
    ERROR_WORD
        .find_iter(text)
        .find(|m| {
            let stop_on = text
                .get(..m.start())
                .and_then(|before| before.get(before.len().checked_sub(8)?..))
                .is_some_and(|tail| tail.eq_ignore_ascii_case("stop on "));
            !stop_on && !CHECKING_AFTER.is_match(&text[m.end()..])
        })
        .map(|m| m.as_str())
}

#[derive(Debug, Clone)]
pub struct YCruncher {
    /// The extracted release directory (holds `Binaries/`).
    install_dir: PathBuf,
    generation: Option<Generation>,
}

impl YCruncher {
    pub fn new(install_dir: impl Into<PathBuf>, generation: Option<Generation>) -> Self {
        Self {
            install_dir: install_dir.into(),
            generation,
        }
    }

    fn binary(&self) -> Result<PathBuf, String> {
        let generation = self
            .generation
            .ok_or("unknown CPU generation: no y-cruncher binary to choose")?;
        require_binary(
            "y-cruncher",
            &self
                .install_dir
                .join("Binaries")
                .join(binary_name(generation)),
        )
    }
}

impl StressBackend for YCruncher {
    fn name(&self) -> &'static str {
        "y-cruncher"
    }

    fn command(&self, cfg: &StressConfig, _work_dir: &Path) -> Result<LaunchSpec, String> {
        let program = self.binary()?;
        let memory = cfg
            .memory_mb
            .filter(|mb| *mb > 0)
            .unwrap_or(DEFAULT_MEMORY_MIB);
        let mut args: Vec<OsString> = HEADLESS_FLAGS.iter().map(OsString::from).collect();
        args.push("stress".into());
        args.push(format!("-M:{memory}M").into());
        args.push(format!("-D:{PER_TEST_SECONDS}").into());
        args.extend(algorithms(cfg.mode).iter().map(OsString::from));
        Ok(LaunchSpec {
            program,
            args,
            env: Vec::new(),
        })
    }

    fn pass_tracker(&self) -> Option<Box<dyn PassTracker>> {
        Some(Box::new(YCruncherPasses::default()))
    }

    fn parse_output(&self, _work_dir: &Path, stdout: &str, stderr: &str, rc: ReturnCode) -> Parsed {
        let raw = format!("{stdout}\n{stderr}");
        let plain = ANSI.replace_all(&raw, "");
        let text = AFFINITY_NOISE.replace_all(&plain, "");
        // Upstream order: "Error(s) encountered", "Coefficient is too large",
        // "Invalid Parameter", FAIL, bare Error. Invalid Parameter is y-cruncher rejecting
        // its command line: an environment fault, not a wrong result.
        if let Some(m) = [&*ENCOUNTERED, &*COEFFICIENT]
            .iter()
            .find_map(|re| re.find(&text))
        {
            return Parsed::Computation(format!("y-cruncher error: {}", m.as_str()));
        }
        if let Some(m) = INVALID_PARAMETER.find(&text) {
            return Parsed::Unavailable(format!(
                "y-cruncher rejected its command line ({}): verdict unavailable",
                m.as_str().trim()
            ));
        }
        if let Some(m) = ENVIRONMENT.find(&text) {
            return Parsed::Unavailable(format!(
                "y-cruncher could not run here ({}): verdict unavailable",
                m.as_str().trim()
            ));
        }
        if let Some(m) = FAIL_WORD.find(&text) {
            return Parsed::Computation(format!("y-cruncher error: {}", m.as_str()));
        }
        if let Some(word) = bare_error(&text) {
            return Parsed::Computation(format!("y-cruncher error: {word}"));
        }
        if let Some((signal, name)) = crash_signal(rc) {
            return Parsed::Crashed {
                signal,
                message: format!("y-cruncher crashed with {name} (exit {rc})"),
            };
        }
        if is_killed_by_us(rc) {
            return Parsed::Pass;
        }
        // y-cruncher stress runs forever: stopping on its own means it never tested.
        if rc == 0 {
            return Parsed::Unavailable(
                "y-cruncher exited on its own (code 0) without being stopped: verdict unavailable"
                    .into(),
            );
        }
        Parsed::Unavailable(format!(
            "y-cruncher exited with code {rc}: verdict unavailable"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRESS_SIGTERM: &str =
        include_str!("../../tests/fixtures/ycruncher-0.8.7-stress-sigterm.stdout.txt");
    const INVALID: &str =
        include_str!("../../tests/fixtures/ycruncher-0.8.7-invalid-parameter.stdout.txt");
    /// Every component test at 5 s each, three loops, then SIGTERM.
    const ALL_TESTS: &str =
        include_str!("../../tests/fixtures/ycruncher-0.8.7-all-tests-sigterm.stdout.txt");
    const CPUSET_SEGV: &str =
        include_str!("../../tests/fixtures/ycruncher-0.8.7-cpuset-worker-segv.stdout.txt");
    const TIME_LIMIT: &str =
        include_str!("../../tests/fixtures/ycruncher-0.8.7-time-limit-exit.stdout.txt");

    /// One loop of y-cruncher 0.8.7 over all eight component tests is done at the second
    /// `Iteration:` line, not before; each test is counted once, in the order it ran.
    #[test]
    fn a_pass_is_one_loop_over_every_component_test() {
        let mut passes = YCruncherPasses::default();
        let done_at = ALL_TESTS.lines().enumerate().find_map(|(i, line)| {
            passes.line(line);
            passes.full_pass().then(|| (i, passes.report()))
        });
        let second_loop = ALL_TESTS
            .lines()
            .enumerate()
            .filter(|(_, l)| l.contains("Iteration:"))
            .nth(1)
            .map(|(i, _)| i);
        let (line, report) = done_at.expect("a full pass");
        assert_eq!(Some(line), second_loop);
        let tests = ["BKT", "BBP", "SFTv4", "SNT", "SVT", "FFTv4", "N63", "VT3"];
        assert_eq!(report.units_done, tests);
        assert_eq!(report.last_unit.as_deref(), Some("VT3"));
    }

    #[derive(Debug, PartialEq)]
    enum Kind {
        Pass,
        Computation,
        Crashed(i32),
        Unavailable,
    }

    fn kind(p: &Parsed) -> Kind {
        match p {
            Parsed::Pass => Kind::Pass,
            Parsed::Computation(_) => Kind::Computation,
            Parsed::Crashed { signal, .. } => Kind::Crashed(*signal),
            Parsed::Exited { .. } | Parsed::Unavailable(_) | Parsed::Apparatus(_) => {
                Kind::Unavailable
            }
        }
    }

    #[test]
    fn real_output_and_return_code_map_to_one_outcome() {
        let cases: [(&str, ReturnCode, Kind); 15] = [
            // Real 0.8.7 runs (ANSI colours, "Stop on Error: Enabled" option line).
            (STRESS_SIGTERM, -15, Kind::Pass),
            (STRESS_SIGTERM, 143, Kind::Pass),
            (TIME_LIMIT, -9, Kind::Pass),
            // Inside a 2-CPU cpuset it fails to pin 14 of 16 threads: noise, not an error.
            (CPUSET_SEGV, -15, Kind::Pass),
            (CPUSET_SEGV, -11, Kind::Crashed(11)),
            (TIME_LIMIT, 0, Kind::Unavailable),
            (INVALID, 0, Kind::Unavailable),
            (
                "Iteration: 5\nError(s) encountered on logical core 3.\n",
                0,
                Kind::Computation,
            ),
            (
                "\x1b[01;31mCoefficient is too large\x1b[0m\n",
                -15,
                Kind::Computation,
            ),
            ("Running BKT: FAILED\n", -15, Kind::Computation),
            (
                "Error Checking: on\n  6   Stop on Error:      Enabled\n",
                -15,
                Kind::Pass,
            ),
            ("", -4, Kind::Crashed(4)),
            ("", 7, Kind::Unavailable),
            // the machine, not the core
            ("Memory Allocation Failed: 1.00 GiB\n", 0, Kind::Unavailable),
            (
                "Fatal Error: This program was not built to run on the processor in your system.\n",
                0,
                Kind::Unavailable,
            ),
        ];
        let yc = YCruncher::new("/opt/yc", Some(Generation::Zen4));
        for (stdout, rc, want) in cases {
            let got = yc.parse_output(Path::new("/w"), stdout, "", rc);
            assert_eq!(kind(&got), want, "rc {rc}: {got:?}");
        }
    }
}
