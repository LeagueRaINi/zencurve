//! AMD SMU mailbox over SMN, per-generation command tables, per-core Curve Optimizer. See DESIGN.md.
//!
//! [`SmuCo`] implements [`zc_core::CoControl`] over any [`zc_hw::SmnAccess`]: the kernel SMN
//! debugfs in production, [`SmuEmulator`] in tests.

pub mod co;
pub mod commands;
pub mod coremap;
pub mod emulator;
pub mod mailbox;
pub mod pbo;
#[cfg(test)]
mod testutil;

pub use co::{CURVE_SHAPER_RANGE, CurveShaperTier, SmuCo, SmuVersion};
pub use commands::{
    CommandSet, MailboxAddrs, MailboxKind, NOT_ANALYSED, co_vetted, command_set, mailbox_addrs,
};
pub use coremap::SlotAddr;
pub use emulator::{Fault, SmuEmulator};
pub use mailbox::is_mailbox_wedged;
pub use zc_hw::Codename;
