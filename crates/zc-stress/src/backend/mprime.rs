// Ported from linux-corecycler src/corecycler/engine/backends/mprime.py (GPL-3.0-or-later).
//! mprime (Prime95 CLI) torture test.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use zc_core::{FftPreset, StressMode};

use super::{
    LaunchSpec, Parsed, ReturnCode, StressBackend, StressConfig, crash_signal, is_killed_by_us,
    require_binary,
};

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
        let (fft_min, fft_max) = fft_range(cfg.fft);
        let flags: String = cpu_flags(cfg.mode)
            .iter()
            .map(|(key, value)| format!("{key}={value}\n"))
            .collect();
        let hyperthreading = u8::from(cfg.threads > 1);
        let threads = cfg.threads;
        // NumCPUs=1 + CoresPerTest=1 keep mprime to one worker instead of one per detected
        // core; EnableSetAffinity=0 stops it re-pinning its threads to core 0's SMT pair.
        let common = format!(
            "V30OptionsConverted=1\nStressTester=1\nUsePrimenet=0\nNumCPUs=1\nCoresPerTest=1\n\
             MinTortureFFT={fft_min}\nMaxTortureFFT={fft_max}\n\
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

    #[test]
    fn prepare_configures_the_spec_and_never_inherits_a_stale_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        fs::write(work.join("results.txt"), "FATAL ERROR: from an earlier run").expect("w");
        let m = Mprime::new("/x/mprime");
        let cfg = StressConfig {
            mode: StressMode::Avx2,
            fft: FftPreset::Small,
            threads: 2,
            memory_mb: None,
            power_plan: zc_core::PowerPlan::Balanced,
        };
        m.prepare(work, &cfg).expect("prepare");
        assert_eq!(m.poll_errors(work), None);
        let local = fs::read_to_string(work.join("local.txt")).expect("local");
        let prime = fs::read_to_string(work.join("prime.txt")).expect("prime");
        for want in [
            "MinTortureFFT=36\nMaxTortureFFT=248\n",
            "TortureHyperthreading=1\nTortureThreads=2\n",
            "NumCPUs=1\nCoresPerTest=1\n",
            "CpuSupportsAVX2=1\nCpuSupportsAVX512F=0\n",
        ] {
            assert!(local.contains(want) && prime.contains(want), "{want}");
        }
        assert!(prime.ends_with("EnableSetAffinity=0\n"));
        fs::remove_file(work.join("prime.txt")).expect("rm");
        assert!(m.assert_prepared(work).is_err());
    }
}
