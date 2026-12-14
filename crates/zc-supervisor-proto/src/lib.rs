//! Line protocol between zencurved and the ESP32-S3 supervisor (DESIGN.md §7), and the
//! supervisor's state machine.
//!
//! `no_std` and allocation-free: the firmware (`firmware/esp32-supervisor`) runs exactly
//! this code on the device, and the host crate (`zc-supervisor`) uses it to format and parse
//! lines and to simulate a device in its tests.
//!
//! Wire format: ASCII text lines terminated by `\n` (a trailing `\r` is ignored), tokens
//! separated by spaces. Additions to the DESIGN.md table, all backward compatible:
//! - `HELLO <host-version> [<unix-seconds>]`: the optional wall-clock time lets the device
//!   stamp `LAST` in Unix time (`unix:<s>`) instead of its own uptime (`uptime:<s>`).
//! - `LAST <stamp> <cause> <outcome>`: the reason is two tokens, what triggered the action
//!   and how the power LED confirmed it.
//! - `ERR <code>`: reply to a line the device cannot execute (unknown, malformed, out of
//!   range, busy, heartbeat while not armed).

#![no_std]

#[cfg(test)]
extern crate std;

mod device;
mod line;
mod wire;

pub use device::{Device, DeviceConfig, Outputs, State, Timing};
pub use line::{FmtBuf, LineBuf, LineEvent};
pub use wire::{
    BadReply, Cause, ErrorCode, LastAction, MAX_ARM_SECONDS, MAX_LINE, MAX_VERSION_LEN, Outcome,
    Power, Request, Response, Stamp, arm_seconds_valid,
};
