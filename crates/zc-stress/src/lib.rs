//! Stress backends (mprime, y-cruncher, stressapptest), the contained workload runner and
//! the pinned tool fetcher. See DESIGN.md.
//!
//! The engine is a port of linux-corecycler (GPL-3.0-or-later); each ported module names
//! its source. The daemon builds a [`StressRunner`] from a [`RunnerConfig`] and must make
//! the containment helper available: either install the `zc-contain` binary next to it
//! ([`ContainHelper::next_to_current_exe`]) or re-execute itself with a hidden subcommand
//! that calls [`containment::helper_main`]. At startup it calls [`reset_frequency_caps`]
//! and [`reset_governors`] (a daemon that died mid-test leaves `freq_cap_mhz` caps and a
//! `high_performance` governor behind) and fetches the pinned tools with [`Tools::ensure`].

pub mod backend;
pub mod bench;
pub mod containment;
pub mod coverage;
pub mod execution;
pub mod freq;
pub mod memory_budget;
mod parallel;
pub mod power;
pub mod runner;
mod scheduler;
pub mod tools;

pub use containment::{Cgroups, ContainHelper};
pub use execution::{CpuTimes, ProcStat, Timings};
pub use freq::reset_frequency_caps;
pub use power::{GovernorReset, reset_governors};
pub use runner::{Binaries, RunnerConfig, StressRunner};
pub use tools::{ToolSpec, ToolStatus, Tools};
