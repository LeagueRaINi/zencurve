// Ported from linux-corecycler src/corecycler/engine/backends/stressapptest.py (GPL-3.0-or-later).
//! stressapptest (Google's memory stress test), from Debian. Like every backend it runs
//! "forever" (`-s 86400`) and the runner stops it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::{
    LaunchSpec, Parsed, ReturnCode, StressBackend, StressConfig, crash_signal, is_killed_by_us,
    require_binary,
};

/// Debian's path.
pub const DEFAULT_BINARY: &str = "/usr/bin/stressapptest";

const PAGE_MB: u32 = 1;
const EMPTY_PAGES_NUMERATOR: u32 = 2;
const EMPTY_PAGES_DENOMINATOR: u32 = 5;

/// stressapptest refusing to start for lack of memory: an environment fault.
pub const ALLOCATION_REFUSALS: [&str; 4] = [
    "freepages < neededpages",
    "not enough pages for io",
    "failed to allocate memory",
    "no memory found to test",
];

/// Stability signatures. Deviation from upstream: upstream matched the bare substring
/// "hardware incident", which every real PASS run prints ("Found 0 hardware incidents",
/// fixture `stressapptest-1.0.11-pass`); only a nonzero count is an error here.
static MEMORY_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)miscompare|hardware error|\b[1-9]\d* hardware incidents?|status: fail")
        .expect("constant pattern compiles")
});
/// stressapptest's own "procedural errors" (setup failed): no memory was judged. Deviation:
/// upstream counted this FAIL line as memory errors.
const PROCEDURAL: &str = "status: fail - test encountered procedural errors";

/// The smallest `-M` stressapptest accepts for `copy_threads` (its InitializePages rule:
/// 1 MiB pages, two fifths of them must be free for the copy threads).
pub fn minimum_memory_mb(copy_threads: u32) -> Option<u32> {
    if copy_threads < 1 {
        return None;
    }
    let empty_pages_needed = copy_threads.div_ceil(EMPTY_PAGES_NUMERATOR);
    Some(empty_pages_needed * EMPTY_PAGES_DENOMINATOR * PAGE_MB)
}

#[derive(Debug, Clone)]
pub struct Stressapptest {
    binary: PathBuf,
}

impl Stressapptest {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
        }
    }
}

impl StressBackend for Stressapptest {
    fn name(&self) -> &'static str {
        "stressapptest"
    }

    fn command(&self, cfg: &StressConfig, _work_dir: &Path) -> Result<LaunchSpec, String> {
        let program = require_binary("stressapptest", &self.binary)?;
        let mut args: Vec<OsString> = ["-W", "-s", "86400", "-m"].map(OsString::from).to_vec();
        args.push(cfg.threads.max(1).to_string().into());
        if let Some(mb) = cfg.memory_mb {
            args.push("-M".into());
            args.push(mb.to_string().into());
        }
        Ok(LaunchSpec {
            program,
            args,
            env: Vec::new(),
        })
    }

    fn parse_output(&self, _work_dir: &Path, stdout: &str, stderr: &str, rc: ReturnCode) -> Parsed {
        let lowered = format!("{stdout}\n{stderr}").to_lowercase();
        if let Some(refusal) = ALLOCATION_REFUSALS.iter().find(|r| lowered.contains(*r)) {
            return Parsed::Unavailable(format!(
                "stressapptest could not allocate its test memory ('{refusal}'): verdict unavailable"
            ));
        }
        let signature = MEMORY_ERROR
            .find_iter(&lowered)
            .find(|m| !lowered[m.start()..].starts_with(PROCEDURAL));
        if let Some(m) = signature {
            return Parsed::Computation(format!(
                "stressapptest: '{}' — memory errors detected",
                m.as_str()
            ));
        }
        if lowered.contains(PROCEDURAL) {
            return Parsed::Unavailable(
                "stressapptest reported procedural errors: verdict unavailable".into(),
            );
        }
        if let Some((signal, name)) = crash_signal(rc) {
            return Parsed::Crashed {
                signal,
                message: format!("stressapptest crashed with {name} (exit {rc})"),
            };
        }
        if stdout.contains("Status: PASS") || is_killed_by_us(rc) {
            return Parsed::Pass;
        }
        if rc != 0 {
            return Parsed::Exited {
                code: rc,
                message: format!("stressapptest exited with code {rc}"),
            };
        }
        Parsed::Pass
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = include_str!("../../tests/fixtures/stressapptest-1.0.11-pass.stdout.txt");
    const SIGTERM: &str =
        include_str!("../../tests/fixtures/stressapptest-1.0.11-sigterm.stdout.txt");
    const REFUSAL: &str =
        include_str!("../../tests/fixtures/stressapptest-1.0.11-alloc-refusal.stdout.txt");

    #[test]
    fn real_output_and_return_code_map_to_one_outcome() {
        let unavailable = |p: &Parsed| matches!(p, Parsed::Unavailable(_));
        let computation = |p: &Parsed| matches!(p, Parsed::Computation(_));
        let pass = |p: &Parsed| *p == Parsed::Pass;
        type Case<'a> = (&'a str, &'a str, ReturnCode, &'a dyn Fn(&Parsed) -> bool);
        let cases: [Case<'_>; 10] = [
            // Real 1.0.11 runs print "Found 0 hardware incidents": upstream failed these.
            (PASS, "", 0, &pass),
            (SIGTERM, "", 0, &pass),
            (REFUSAL, "", 0, &unavailable),
            (
                "",
                "Process Error: freepages < neededpages.\n",
                1,
                &unavailable,
            ),
            (
                "Hardware Error: miscompare at 0x1000\n",
                "",
                0,
                &computation,
            ),
            ("Stats: Found 3 hardware incidents\n", "", 1, &computation),
            (
                "Status: FAIL - test discovered HW problems\n",
                "",
                1,
                &computation,
            ),
            // its own setup failed: no memory was judged
            (
                "Process Error: Sat::Initialize() failed\nStatus: FAIL - test encountered procedural errors\n",
                "",
                1,
                &unavailable,
            ),
            ("", "", -7, &|p| {
                matches!(p, Parsed::Crashed { signal: 7, .. })
            }),
            ("", "", 3, &|p| matches!(p, Parsed::Exited { code: 3, .. })),
        ];
        let sat = Stressapptest::new("/x");
        for (stdout, stderr, rc, ok) in cases {
            let got = sat.parse_output(Path::new("/w"), stdout, stderr, rc);
            assert!(ok(&got), "rc {rc}: {stdout:.60}{stderr:.60} -> {got:?}");
        }
    }

    #[test]
    fn the_minimum_is_the_smallest_size_stressapptest_accepts() {
        // stressapptest's own rule: two fifths of the 1 MiB pages must cover the copy threads.
        let accepts = |mb: u32, threads: u32| mb / 5 * 2 >= threads;
        for threads in [1, 2, 3, 16, 17, 255, 256] {
            let min = minimum_memory_mb(threads).expect("min");
            assert!(
                accepts(min, threads) && !accepts(min - 1, threads),
                "{threads}"
            );
        }
        assert_eq!(minimum_memory_mb(0), None);
    }
}
