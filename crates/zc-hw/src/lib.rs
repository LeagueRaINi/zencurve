//! Hardware access: SMN debugfs, topology (CoreId <-> CPUs), telemetry, kernel event reader. See DESIGN.md.
//!
//! Every reader takes a filesystem root (`/` in production) so tests run against fixture
//! trees. Linux CPU numbers stay inside this crate and zc-stress (invariant I1): the public
//! results speak [`zc_core::CoreId`].

pub mod cpu;
pub mod fans;
mod fsutil;
pub mod identity;
pub mod kernel;
mod process;
pub mod smn;
pub mod telemetry;
pub mod topology;

pub use cpu::Codename;
pub use fans::Fans;
pub use fsutil::parse_cpu_list;
pub use kernel::{JournalKernelEvents, read_boot_id};
pub use smn::{DebugfsSmn, MemSmn, SmnAccess};
pub use telemetry::SysTelemetry;
pub use topology::{HwCore, HwTopology, discover};
