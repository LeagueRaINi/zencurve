// Ported from linux-corecycler src/corecycler/engine/backends/mprime.py (GPL-3.0-or-later).
//! mprime (Prime95 CLI) torture test.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use zc_core::{CoverageReport, FftPreset, StressMode};

use super::{
    LaunchSpec, Parsed, ReturnCode, StressBackend, StressConfig, crash_signal, is_killed_by_us,
    require_binary,
};
use crate::coverage::PassTracker;

/// FFT ranges in K per preset (Prime95 30.x conventions).
pub fn fft_range(preset: FftPreset) -> (u32, u32) {
    match preset {
        FftPreset::Smallest => (4, 21),
        FftPreset::Small => (36, 248),
        FftPreset::Large => (426, 8192),
        FftPreset::Huge => (8960, 65536),
        FftPreset::All => (4, 65536),
        FftPreset::Moderate => (1344, 4096),
        FftPreset::Heavy => (4, 1344),
        FftPreset::HeavyShort => (4, 160),
    }
}

/// Instruction-set selection: these `CpuSupports*` overrides steer the FFT implementation
/// (SSE -> Pentium4 type-1, AVX -> AVX, AVX2 -> FMA3, AVX512 -> AVX-512). The AVX-512 key
/// is `CpuSupportsAVX512F`.
pub fn cpu_flags(mode: StressMode) -> [(&'static str, u8); 5] {
    let (avx, fma3, avx2, avx512) = match mode {
        StressMode::Sse => (0, 0, 0, 0),
        StressMode::Avx => (1, 0, 0, 0),
        StressMode::Avx2 => (1, 1, 1, 0),
        StressMode::Avx512 => (1, 1, 1, 1),
    };
    [
        ("CpuSupportsAVX", avx),
        ("CpuSupportsFMA3", fma3),
        ("CpuSupportsFMA4", 0),
        ("CpuSupportsAVX2", avx2),
        ("CpuSupportsAVX512F", avx512),
    ]
}

/// Fatal error signatures (Prime95 30.19b20 commonb.c SELFFAIL*/ERRMSG*; torture errors go
/// to both stdout and results.txt). "Worker stopped." is the benign graceful-stop line.
const FATAL_PATTERNS: [&str; 14] = [
    r"FATAL ERROR",
    r"ERROR: ILLEGAL SUMOUT",
    r"Possible hardware failure",
    r"Hardware failure detected",
    r"Maximum number of warnings exceeded",
    r"TORTURE TEST FAILED",
    r"Torture Test completed .* - [1-9]\d* errors",
    r"ERROR: SUM\(INPUTS\) != SUM\(OUTPUTS\)",
    r"ERROR: Shift counter corrupt",
    r"ERROR: Illegal double encountered",
    r"ERROR: FFT data has been zeroed",
    r"ERROR: Jacobi error check failed",
    r"Warning: ILLEGAL SUMOUT",
    r"Warning: SUMOUT MISMATCH",
];

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant pattern compiles")
}

static FATAL: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    FATAL_PATTERNS
        .iter()
        .map(|p| re(&format!("(?i){p}")))
        .collect()
});
static SELF_TEST_PASSED: LazyLock<Regex> = LazyLock::new(|| re(r"Self-test \d+K?.* passed!"));
static TORTURE_COMPLETED: LazyLock<Regex> =
    LazyLock::new(|| re(r"Torture Test completed \d+ tests"));

/// The start of a torture test on one FFT (30.19b20 stdout, after the `[Worker ...]`
/// stamp): `Test 1 (thread 2 of 2), 120000 Lucas-Lehmer in-place iterations of M827279 using
/// Pentium4 type-1 FFT length 40K, Pass1=32, ...` when every thread runs its own FFT (small
/// sizes), `Test 1, 36000 Lucas-Lehmer in-place iterations of M8716289 using FMA3 FFT length
/// 448K, ..., 2 threads.` when the threads share one (large sizes).
static TEST_STARTED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"Test \d+(?: \(thread (\d+) of \d+\))?, \d+ Lucas-Lehmer ((?:in-place )?)iterations of M\d+ using (.*?)FFT length (\d+)([KM]?)\b",
    )
});
/// `Self-test 40K (thread 2 of 2) passed!` / `Self-test 448K passed!`: the size is done.
static SIZE_PASSED: LazyLock<Regex> =
    LazyLock::new(|| re(r"Self-test (\d+)([KM]?)(?: \(thread (\d+) of \d+\))? passed!"));
/// `Hardware failure detected running 5600K FFT size`.
static FAILED_AT: LazyLock<Regex> = LazyLock::new(|| re(r"running (\d+)([KM]?) FFT size"));

/// An FFT length as mprime prints it (`40K`, `12M`), in K.
fn kib(number: &str, unit: &str) -> Option<u32> {
    let n: u32 = number.parse().ok()?;
    match unit {
        "M" => n.checked_mul(1024),
        _ => Some(n),
    }
}

/// An FFT length (K) the way mprime prints it: `M` for whole multiples of 1M.
fn fft_words(k: u32) -> String {
    if k >= 1024 && k.is_multiple_of(1024) {
        format!("{}M", k / 1024)
    } else {
        format!("{k}K")
    }
}

/// One torture thread's way through the FFT list (thread 0: the threads sharing one FFT).
#[derive(Debug, Default)]
struct ThreadPass {
    /// The FFT it is on: (in-place, implementation, size in K), e.g. (true, "FMA3", 448).
    current: Option<(bool, String, u32)>,
    done: Vec<(bool, String, u32)>,
    /// It started an FFT it had already finished: it went through its whole list.
    wrapped: bool,
}

/// One full pass of mprime's torture list, read from its stdout: every torture thread went
/// through its whole list of FFTs and started one it had already finished. No order is
/// assumed: 30.19b20 runs AVX2 large as 5600K, 448K, 480K, 512K, 560K, 5760K, 640K, ...
/// (measured on the 7700X). An FFT is its size, implementation and in-place mode together;
/// sizes compare in K (the same size prints as `9M` when it starts and `9216K` when it
/// passes).
#[derive(Debug, Default)]
pub struct MprimePasses {
    threads: BTreeMap<u32, ThreadPass>,
    /// Sizes (K) finished by any thread, in order of first finish.
    sizes: Vec<u32>,
    /// The size of the latest line that names one.
    last: Option<u32>,
}

impl PassTracker for MprimePasses {
    fn line(&mut self, line: &str) {
        if let Some(c) = TEST_STARTED.captures(line) {
            let thread = c.get(1).and_then(|t| t.as_str().parse().ok()).unwrap_or(0);
            let in_place = c.get(2).is_some_and(|m| !m.as_str().is_empty());
            let fft = c.get(3).map_or("", |m| m.as_str().trim()).to_string();
            let Some(size) = c
                .get(4)
                .and_then(|n| kib(n.as_str(), c.get(5).map_or("", |u| u.as_str())))
            else {
                return;
            };
            let key = (in_place, fft, size);
            let t = self.threads.entry(thread).or_default();
            if t.done.contains(&key) {
                t.wrapped = true;
            }
            t.current = Some(key);
            self.last = Some(size);
        } else if let Some(c) = SIZE_PASSED.captures(line) {
            let Some(size) = c
                .get(1)
                .and_then(|n| kib(n.as_str(), c.get(2).map_or("", |u| u.as_str())))
            else {
                return;
            };
            let thread = c.get(3).and_then(|t| t.as_str().parse().ok()).unwrap_or(0);
            let t = self.threads.entry(thread).or_default();
            if let Some(key) = t.current.take().filter(|k| k.2 == size)
                && !t.done.contains(&key)
            {
                t.done.push(key);
            }
            if !self.sizes.contains(&size) {
                self.sizes.push(size);
            }
            self.last = Some(size);
        } else if let Some(c) = FAILED_AT.captures(line) {
            self.last = c
                .get(1)
                .and_then(|n| kib(n.as_str(), c.get(2).map_or("", |u| u.as_str())))
                .or(self.last);
        }
    }

    fn full_pass(&self) -> bool {
        !self.threads.is_empty() && self.threads.values().all(|t| t.wrapped)
    }

    fn report(&self) -> CoverageReport {
        CoverageReport {
            units_done: self.sizes.iter().map(|k| fft_words(*k)).collect(),
            full_pass: self.full_pass(),
            last_unit: self.last.map(fft_words),
        }
    }
}

const RUN_FILES: [&str; 3] = ["results.txt", "prime.log", "prime.spl"];

/// The first fatal signature in `text`, as the verdict message.
fn fatal_in(text: &str) -> Option<String> {
    FATAL
        .iter()
        .find_map(|re| re.find(text))
        .map(|m| format!("mprime error: {}", m.as_str()))
}

#[derive(Debug, Clone)]
pub struct Mprime {
    binary: PathBuf,
}

impl Mprime {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
        }
    }
}

impl StressBackend for Mprime {
    fn name(&self) -> &'static str {
        "mprime"
    }

    fn prepare(&self, work_dir: &Path, cfg: &StressConfig) -> io::Result<()> {
        fs::create_dir_all(work_dir)?;
        // A stale results.txt (abort, hard crash) would be re-read by parse_output and
        // poll_errors and fail every later run: each run starts clean.
        for name in RUN_FILES {
            remove_if_present(&work_dir.join(name))?;
        }
        let (fft_min, fft_max) = cfg.fft_pin_k.map_or(fft_range(cfg.fft), |k| (k, k));
        let torture_minutes = cfg.torture_minutes.max(1);
        let flags: String = cpu_flags(cfg.mode)
            .iter()
            .map(|(key, value)| format!("{key}={value}\n"))
            .collect();
        let hyperthreading = u8::from(cfg.threads > 1);
        let threads = cfg.threads;
        // NumCPUs=1 + CoresPerTest=1 keep mprime to one worker instead of one per detected
        // core; EnableSetAffinity=0 stops it re-pinning its threads to core 0's SMT pair.
        // TortureTime: minutes per FFT size. At 1 each size gets one test (well under a
        // minute on a 7700X) before the next. With mprime's default a size ran for more than
        // 5 minutes (measured), so a 300 s test never left its first size and a full pass of
        // a preset took hours.
        let common = format!(
            "V30OptionsConverted=1\nStressTester=1\nUsePrimenet=0\nNumCPUs=1\nCoresPerTest=1\n\
             MinTortureFFT={fft_min}\nMaxTortureFFT={fft_max}\nTortureTime={torture_minutes}\n\
             TortureHyperthreading={hyperthreading}\nTortureThreads={threads}\n"
        );
        fs::write(
            work_dir.join("local.txt"),
            format!("ErrorCheck=1\nSumInputsErrorCheck=1\n{common}{flags}"),
        )?;
        fs::write(
            work_dir.join("prime.txt"),
            format!("{common}{flags}EnableSetAffinity=0\n"),
        )
    }

    fn assert_prepared(&self, work_dir: &Path) -> io::Result<()> {
        for name in ["local.txt", "prime.txt"] {
            let path = work_dir.join(name);
            if let Err(e) = fs::File::open(&path) {
                return Err(io::Error::new(
                    e.kind(),
                    format!(
                        "refusing to launch mprime: {} is missing or unreadable ({e}), and mprime \
                         without config spawns one self-pinned worker per core",
                        path.display()
                    ),
                ));
            }
        }
        Ok(())
    }

    fn command(&self, _cfg: &StressConfig, work_dir: &Path) -> Result<LaunchSpec, String> {
        let program = require_binary("mprime", &self.binary)?;
        let mut work_arg = OsString::from("-W");
        work_arg.push(work_dir.as_os_str());
        // The release tarball ships libgmp.so.10 next to the binary, which has no RUNPATH.
        let env = program
            .parent()
            .map(|dir| {
                vec![(
                    OsString::from("LD_LIBRARY_PATH"),
                    dir.as_os_str().to_owned(),
                )]
            })
            .unwrap_or_default();
        Ok(LaunchSpec {
            program,
            args: vec![OsString::from("-t"), work_arg],
            env,
        })
    }

    fn parse_output(&self, work_dir: &Path, stdout: &str, stderr: &str, rc: ReturnCode) -> Parsed {
        let mut combined = format!("{stdout}\n{stderr}");
        let results = work_dir.join("results.txt");
        match fs::read(&results) {
            Ok(bytes) => {
                combined.push('\n');
                combined.push_str(&String::from_utf8_lossy(&bytes));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            // Fail closed: without results.txt a real error could pass unseen.
            Err(e) => {
                return Parsed::Unavailable(format!(
                    "Failed to read results.txt ({e}) — verdict unavailable"
                ));
            }
        }
        if let Some(message) = fatal_in(&combined) {
            return Parsed::Computation(message);
        }
        // A crash overrides any earlier "Self-test passed" line.
        if let Some((signal, name)) = crash_signal(rc) {
            return Parsed::Crashed {
                signal,
                message: format!("mprime crashed with {name} (exit {rc})"),
            };
        }
        if is_killed_by_us(rc) {
            return Parsed::Pass;
        }
        if SELF_TEST_PASSED.is_match(&combined) || TORTURE_COMPLETED.is_match(&combined) {
            return Parsed::Pass;
        }
        if rc != 0 {
            return Parsed::Exited {
                code: rc,
                message: format!("mprime exited with code {rc}"),
            };
        }
        Parsed::Pass
    }

    fn pass_tracker(&self) -> Option<Box<dyn PassTracker>> {
        Some(Box::new(MprimePasses::default()))
    }

    /// mprime keeps running after a computation error (it lands in results.txt), so the
    /// file is polled live instead of burning the whole test duration.
    fn poll_errors(&self, work_dir: &Path) -> Option<String> {
        let bytes = fs::read(work_dir.join("results.txt")).ok()?;
        fatal_in(&String::from_utf8_lossy(&bytes))
    }

    fn cleanup(&self, work_dir: &Path, preserve_on_error: bool) {
        // Preserved diagnostics are RENAMED so a later run in the same directory never
        // re-parses an old error as its own.
        if preserve_on_error {
            for name in ["results.txt", "prime.log"] {
                let path = work_dir.join(name);
                if path.exists()
                    && let Err(e) = fs::rename(&path, work_dir.join(format!("failed-{name}")))
                {
                    tracing::warn!("keeping {} for post-mortem failed: {e}", path.display());
                }
            }
        }
        for name in [
            "prime.txt",
            "local.txt",
            "prime.log",
            "results.txt",
            "prime.spl",
        ] {
            if let Err(e) = remove_if_present(&work_dir.join(name)) {
                tracing::warn!("removing {name} in {} failed: {e}", work_dir.display());
            }
        }
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGTERM_FIXTURE: &str =
        include_str!("../../tests/fixtures/mprime-30.19b20-sigterm.stdout.txt");

    #[test]
    fn output_and_return_code_map_to_one_outcome() {
        let computation = |m: &str| Parsed::Computation(format!("mprime error: {m}"));
        let cases: [(String, ReturnCode, Parsed); 10] = [
            // Real 30.19b20 run stopped by SIGTERM: graceful exit 0, "- 0 errors" summary.
            (SIGTERM_FIXTURE.into(), 0, Parsed::Pass),
            (SIGTERM_FIXTURE.into(), -15, Parsed::Pass),
            (
                format!("{SIGTERM_FIXTURE}FATAL ERROR: Rounding was 0.5, expected less than 0.4\n"),
                -15,
                computation("FATAL ERROR"),
            ),
            (
                "Torture Test completed 20 tests in 2 hours, 15 minutes - 1 errors, 0 warnings."
                    .into(),
                0,
                computation("Torture Test completed 20 tests in 2 hours, 15 minutes - 1 errors"),
            ),
            (
                "Hardware failure detected running 288K FFT size".into(),
                0,
                computation("Hardware failure detected"),
            ),
            (
                "Warning: SUMOUT MISMATCH".into(),
                -9,
                computation("Warning: SUMOUT MISMATCH"),
            ),
            // A crash overrides an earlier pass line.
            (
                "[Worker #1] Self-test 240K passed!\n".into(),
                -11,
                Parsed::Crashed {
                    signal: 11,
                    message: "mprime crashed with SIGSEGV (exit -11)".into(),
                },
            ),
            (
                "Self-test 4K (thread 2 of 2) passed!\n[Worker #1] Worker stopped.\n".into(),
                0,
                Parsed::Pass,
            ),
            (
                "".into(),
                42,
                Parsed::Exited {
                    code: 42,
                    message: "mprime exited with code 42".into(),
                },
            ),
            ("".into(), 0, Parsed::Pass),
        ];
        let dir = tempfile::tempdir().expect("tempdir");
        for (stdout, rc, want) in cases {
            let got = Mprime::new("/x").parse_output(dir.path(), &stdout, "", rc);
            assert_eq!(got, want, "rc {rc}: {stdout:.80}");
        }
    }

    #[test]
    fn results_txt_errors_are_seen_live_and_an_unreadable_file_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let m = Mprime::new("/x");
        fs::write(
            dir.path().join("results.txt"),
            "Self-test 36K passed!\nFATAL ERROR: Rounding was 0.5\n",
        )
        .expect("w");
        assert_eq!(
            m.poll_errors(dir.path()).as_deref(),
            Some("mprime error: FATAL ERROR")
        );
        assert!(matches!(
            m.parse_output(dir.path(), "", "", -15),
            Parsed::Computation(_)
        ));
        fs::remove_file(dir.path().join("results.txt")).expect("rm");
        // Present but unreadable as a file: never a pass.
        fs::create_dir(dir.path().join("results.txt")).expect("mkdir");
        assert!(matches!(
            m.parse_output(dir.path(), "", "", -15),
            Parsed::Unavailable(_)
        ));
    }

    /// mprime 30.19b20 at one minute per FFT size on both threads of one 7700X core, until
    /// SIGTERM after its first full pass.
    const AVX2_SMALL: &str =
        include_str!("../../tests/fixtures/mprime-30.19b20-avx2-small-pass.stdout.txt");
    const AVX2_LARGE: &str =
        include_str!("../../tests/fixtures/mprime-30.19b20-avx2-large-pass.stdout.txt");
    const SSE_HUGE: &str =
        include_str!("../../tests/fixtures/mprime-30.19b20-sse-huge-pass.stdout.txt");

    /// The line (0-based) on which the tracker first reports a full pass, and its report.
    fn pass_line(stdout: &str) -> Option<(usize, CoverageReport)> {
        let mut passes = MprimePasses::default();
        stdout.lines().enumerate().find_map(|(i, line)| {
            passes.line(line);
            passes.full_pass().then(|| (i, passes.report()))
        })
    }

    /// The line of the `n`th test (1-based) that starts on FFT length `size`.
    fn nth_start(stdout: &str, size: &str, n: usize) -> Option<usize> {
        let needle = format!("FFT length {size},");
        stdout
            .lines()
            .enumerate()
            .filter(|(_, l)| l.contains(&needle))
            .nth(n - 1)
            .map(|(i, _)| i)
    }

    /// One full pass ends on the line where the last torture thread starts an FFT it had
    /// finished, whatever the order:
    /// - AVX2 small: each thread runs its own FFTs and the threads take turns, so the pass
    ///   waits for the second thread's restart (the 4th test on 36K), not the first one's.
    /// - AVX2 large: the threads share one FFT, run 5600K, 448K, 480K, ... with larger sizes
    ///   mixed in, and the second round starts in another order (448K).
    /// - SSE huge: a size starts as `9M` and passes as `9216K`, which is one size.
    #[test]
    fn a_pass_ends_when_every_torture_thread_wraps() {
        for (name, stdout, restart, n, sizes, opening) in [
            (
                "AVX2 small",
                AVX2_SMALL,
                "36K",
                4,
                21,
                ["36K", "40K", "48K"],
            ),
            (
                "AVX2 large",
                AVX2_LARGE,
                "448K",
                2,
                50,
                ["5600K", "448K", "480K"],
            ),
            (
                "SSE huge",
                SSE_HUGE,
                "8960K",
                2,
                30,
                ["8960K", "9M", "9600K"],
            ),
        ] {
            let (line, report) = pass_line(stdout).unwrap_or_else(|| panic!("{name}: no pass"));
            assert_eq!(Some(line), nth_start(stdout, restart, n), "{name}");
            assert_eq!(
                report.units_done.len(),
                sizes,
                "{name}: {:?}",
                report.units_done
            );
            assert_eq!(report.units_done[..3], opening, "{name}");
            assert_eq!(report.last_unit.as_deref(), Some(restart), "{name}");
        }
    }

    /// A run cut short reports the sizes it finished and no pass; a hardware failure names
    /// the size it failed on as the last one.
    #[test]
    fn a_failure_names_the_size_it_failed_on() {
        let mut passes = MprimePasses::default();
        let start_448 = nth_start(AVX2_LARGE, "448K", 1).expect("448K");
        for line in AVX2_LARGE.lines().take(start_448 + 1) {
            passes.line(line);
        }
        passes.line(
            "[Worker Dec 18 13:10] Hardware failure detected running 5600K FFT size, consult \
             stress.txt file.",
        );
        let report = passes.report();
        assert_eq!(report.units_done, ["5600K"]);
        assert!(!report.full_pass);
        assert_eq!(report.last_unit.as_deref(), Some("5600K"));
    }

    #[test]
    fn prepare_configures_the_spec_and_never_inherits_a_stale_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        fs::write(work.join("results.txt"), "FATAL ERROR: from an earlier run").expect("w");
        let m = Mprime::new("/x/mprime");
        use zc_core::{Backend, StressSpec};
        let spec = StressSpec::new(Backend::Mprime, StressMode::Avx2, FftPreset::Small);
        let cfg = StressConfig::of(&spec, 2, None, zc_core::PowerPlan::Balanced);
        m.prepare(work, &cfg).expect("prepare");
        assert_eq!(m.poll_errors(work), None);
        let local = fs::read_to_string(work.join("local.txt")).expect("local");
        let prime = fs::read_to_string(work.join("prime.txt")).expect("prime");
        for want in [
            "MinTortureFFT=36\nMaxTortureFFT=248\nTortureTime=1\n",
            "TortureHyperthreading=1\nTortureThreads=2\n",
            "NumCPUs=1\nCoresPerTest=1\n",
            "CpuSupportsAVX2=1\nCpuSupportsAVX512F=0\n",
        ] {
            assert!(local.contains(want) && prime.contains(want), "{want}");
        }
        assert!(prime.ends_with("EnableSetAffinity=0\n"));
        fs::remove_file(work.join("prime.txt")).expect("rm");
        assert!(m.assert_prepared(work).is_err());

        // one size, continuously, at three minutes per test round
        let pinned = StressSpec {
            torture_minutes: 3,
            fft_pin_k: Some(5600),
            ..StressSpec::new(Backend::Mprime, StressMode::Avx2, FftPreset::Large)
        };
        let cfg = StressConfig::of(&pinned, 2, None, zc_core::PowerPlan::Balanced);
        m.prepare(work, &cfg).expect("prepare");
        let want = "MinTortureFFT=5600\nMaxTortureFFT=5600\nTortureTime=3\n";
        for name in ["local.txt", "prime.txt"] {
            let text = fs::read_to_string(work.join(name)).expect("config");
            assert!(text.contains(want), "{name}: {text}");
        }
    }
}
