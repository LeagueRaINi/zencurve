// Ported from linux-corecycler src/corecycler/monitor/msr.py and src/corecycler/tuner/engine.py `_stretch_sampler` (GPL-3.0-or-later).
//! Clock stretch under sustained load: APERF/MPERF of the core's first logical CPU,
//! sampled in 5 s windows after a 5 s warmup; the peak over windows the CPU spent at
//! least 90 % busy. Stretch = (1 - ΔAPERF/ΔMPERF) * 100, clamped at 0 (turbo can make the
//! ratio exceed 1).

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::{Duration, Instant};

use zc_core::CpuId;

use crate::execution::{CpuTimes, busy_fraction};

pub const DEFAULT_MSR_ROOT: &str = "/dev/cpu";
/// Actual performance: counts at the actual core clock.
pub const MSR_APERF: u64 = 0xE8;
/// Maximum performance: counts at the reference clock.
pub const MSR_MPERF: u64 = 0xE7;

/// Skip startup noise (exec, turbo ramp).
const WARMUP: Duration = Duration::from_secs(5);
const INTERVAL: Duration = Duration::from_secs(5);
/// A window counts only under sustained load.
const MIN_BUSY: f64 = 0.9;

pub(crate) fn read_msr(file: &File, register: u64) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    file.read_exact_at(&mut buf, register)?;
    Ok(u64::from_le_bytes(buf))
}

/// Stretch in percent between two (APERF, MPERF) readings; `None` without MPERF progress.
pub fn stretch_pct(prev: (u64, u64), now: (u64, u64)) -> Option<f64> {
    let d_aperf = now.0.wrapping_sub(prev.0);
    let d_mperf = now.1.wrapping_sub(prev.1);
    if d_mperf == 0 {
        return None;
    }
    let ratio = d_aperf as f64 / d_mperf as f64;
    Some(((1.0 - ratio) * 100.0).max(0.0))
}

/// Reads one MSR of the sampled CPU (the device's file offset is the register number).
type ReadMsr = Box<dyn Fn(u64) -> io::Result<u64>>;

pub(crate) struct StretchSampler {
    read: ReadMsr,
    cpu: CpuId,
    next: Instant,
    primed: bool,
    prev: Option<(u64, u64)>,
    busy_prev: Option<(u64, u64)>,
    peak: Option<f64>,
}

impl StretchSampler {
    /// `<msr_root>/<cpu>/msr`, probed like upstream (an MPERF read must succeed).
    pub(crate) fn open(msr_root: &Path, cpu: CpuId, start: Instant) -> io::Result<Self> {
        let msr = File::open(msr_root.join(cpu.0.to_string()).join("msr"))?;
        read_msr(&msr, MSR_MPERF)?;
        Ok(Self::new(
            Box::new(move |register| read_msr(&msr, register)),
            cpu,
            start,
        ))
    }

    fn new(read: ReadMsr, cpu: CpuId, start: Instant) -> Self {
        Self {
            read,
            cpu,
            next: start + WARMUP,
            primed: false,
            prev: None,
            busy_prev: None,
            peak: None,
        }
    }

    fn counters(&self) -> Option<(u64, u64)> {
        Some(((self.read)(MSR_APERF).ok()?, (self.read)(MSR_MPERF).ok()?))
    }

    /// Call often; acts once per window.
    pub(crate) fn tick(&mut self, now: Instant, cpu_times: &dyn CpuTimes) {
        if now < self.next {
            return;
        }
        self.next = now + INTERVAL;
        let counters = self.counters();
        let busy_now = cpu_times.sample(self.cpu);
        if !self.primed {
            // Fresh baseline after the warmup: startup noise is discarded.
            (self.prev, self.busy_prev, self.primed) = (counters, busy_now, true);
            return;
        }
        let busy = busy_fraction(self.busy_prev, busy_now);
        self.busy_prev = busy_now;
        let Some(counters) = counters else { return };
        let stretch = self.prev.and_then(|prev| stretch_pct(prev, counters));
        self.prev = Some(counters);
        // A window without sustained load measures boost/idle behaviour, not stretch.
        if let Some(stretch) = stretch
            && busy.is_none_or(|b| b >= MIN_BUSY)
        {
            self.peak = Some(self.peak.map_or(stretch, |p| p.max(stretch)));
        }
    }

    /// The peak stretch over the qualifying windows, if any.
    pub(crate) fn peak(&self) -> Option<f32> {
        self.peak.map(|p| p as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct Cpu(Mutex<(u64, u64)>);

    impl Cpu {
        /// Advance 100 jiffies, `busy` of them non-idle.
        fn run(&self, busy: u64) {
            if let Ok(mut t) = self.0.lock() {
                *t = (t.0 + 100 - busy, t.1 + 100);
            }
        }
    }

    impl CpuTimes for Cpu {
        fn sample(&self, _cpu: CpuId) -> Option<(u64, u64)> {
            self.0.lock().ok().map(|t| *t)
        }
    }

    #[test]
    fn the_peak_of_busy_windows_after_warmup_is_reported() {
        // An msr device is found and probed in `<root>/<cpu>/msr`; a missing one is no sampler.
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(root.path().join("2")).expect("mkdir");
        std::fs::write(root.path().join("2/msr"), [0u8; 256]).expect("msr");
        let t0 = Instant::now();
        assert!(StretchSampler::open(root.path(), CpuId(2), t0).is_ok());
        assert!(StretchSampler::open(root.path(), CpuId(3), t0).is_err());

        let regs = Rc::new(Cell::new((u64::MAX - 499, 1_000u64)));
        let set = |aperf: u64, mperf: u64| regs.set((aperf, mperf));
        let fake = Rc::clone(&regs);
        let read: ReadMsr = Box::new(move |register| match register {
            MSR_APERF => Ok(fake.get().0),
            MSR_MPERF => Ok(fake.get().1),
            other => Err(io::Error::other(format!("register {other:#x}"))),
        });
        let cpu = Cpu::default();
        let at = |s| t0 + Duration::from_secs(s);
        let mut s = StretchSampler::new(read, CpuId(2), t0);
        // warmup: nothing sampled, even under stretch
        set(u64::MAX - 499 + 100, 1_100);
        s.tick(at(1), &cpu);
        // baseline after the warmup
        s.tick(at(5), &cpu);
        // busy window, 5 % stretch, APERF wrapping past 2^64
        set(550, 2_100);
        cpu.run(100);
        s.tick(at(10), &cpu);
        assert_eq!(s.peak().map(|p| (p * 10.0).round()), Some(50.0));
        // an idle window stretching 50 % is not evidence
        set(1_050, 3_100);
        cpu.run(10);
        s.tick(at(15), &cpu);
        // a busy 1 % window keeps the 5 % peak
        set(2_040, 4_100);
        cpu.run(95);
        s.tick(at(20), &cpu);
        assert_eq!(s.peak().map(|p| (p * 10.0).round()), Some(50.0));
    }
}
