//! What a worker can see of its CPU's own state: the cycles it actually ran (APERF) and
//! how often and how long it slept in its deepest idle state (cpuidle). Both are read
//! from the CPU the worker is pinned to, between bursts.

use std::fs::{self, File};
use std::os::unix::fs::FileExt;

/// Actual cycles in C0, counted at the clock the core runs at.
const MSR_APERF: u64 = 0xe8;

/// The APERF counter of one CPU, through the msr driver (root, `msr` module loaded).
#[derive(Debug)]
pub struct Aperf(File);

impl Aperf {
    /// `None` where the counter cannot be read: no msr driver, no permission, a VM.
    pub fn open(cpu: u32) -> Option<Self> {
        let aperf = Self(File::open(format!("/dev/cpu/{cpu}/msr")).ok()?);
        aperf.read()?;
        Some(aperf)
    }

    pub fn read(&self) -> Option<u64> {
        let mut bytes = [0; 8];
        self.0.read_exact_at(&mut bytes, MSR_APERF).ok()?;
        Some(u64::from_le_bytes(bytes))
    }
}

/// The deepest idle state a CPU may enter, and its counters.
#[derive(Debug)]
pub struct DeepIdle {
    /// As cpuidle names it (`C3`, `C6`...).
    pub name: String,
    usage: File,
    time: File,
}

impl DeepIdle {
    /// `None` without a cpuidle driver (a VM, `idle=poll`) or without an enabled state.
    pub fn open(cpu: u32) -> Option<Self> {
        let dir = format!("/sys/devices/system/cpu/cpu{cpu}/cpuidle");
        let deepest = (0..)
            .map(|index| format!("{dir}/state{index}"))
            .take_while(|state| fs::metadata(state).is_ok())
            .filter(|state| {
                fs::read_to_string(format!("{state}/disable")).is_ok_and(|text| text.trim() == "0")
            })
            .last()?;
        let probe = Self {
            name: fs::read_to_string(format!("{deepest}/name"))
                .ok()?
                .trim()
                .replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "_"),
            usage: File::open(format!("{deepest}/usage")).ok()?,
            time: File::open(format!("{deepest}/time")).ok()?,
        };
        probe.read()?;
        Some(probe)
    }

    /// Entries into the state and microseconds spent in it, since boot.
    pub fn read(&self) -> Option<(u64, u64)> {
        Some((counter(&self.usage)?, counter(&self.time)?))
    }
}

/// A sysfs counter: a read from offset 0 makes the kernel print it afresh, so the file
/// stays open and costs one system call per read.
fn counter(file: &File) -> Option<u64> {
    let mut text = [0; 32];
    let len = file.read_at(&mut text, 0).ok()?;
    std::str::from_utf8(text.get(..len)?)
        .ok()?
        .trim()
        .parse()
        .ok()
}
