//! SMU mailbox response codes and their meaning, shared by the mailbox (zc-smu) and
//! [`crate::HwError::Smu`]. [RS] smu.h `enum smu_return_val`; [ZS] SMU.cs `enum Status`.

pub const STATUS_OK: u32 = 0x01;
pub const STATUS_FAILED: u32 = 0xFF;
pub const STATUS_UNKNOWN_CMD: u32 = 0xFE;
pub const STATUS_REJECTED_PREREQ: u32 = 0xFD;
pub const STATUS_REJECTED_BUSY: u32 = 0xFC;
/// No response: the response register stayed 0 for every poll after our command was sent.
pub const STATUS_NO_RESPONSE: u32 = 0x00;
/// The mailbox was busy BEFORE our command: the response register stayed 0 for the whole
/// poll budget, so a previous command never completed (or a process died between clearing
/// it and firing). Nothing of ours was written. Not an SMU status (those are 8-bit): the
/// daemon reports "SMU mailbox wedged: reboot required".
pub const STATUS_MAILBOX_WEDGED: u32 = 0x100;

/// What a response code means, in words.
pub fn status_name(status: u32) -> &'static str {
    match status {
        STATUS_OK => "ok",
        STATUS_FAILED => "failed",
        STATUS_UNKNOWN_CMD => "unknown command",
        STATUS_REJECTED_PREREQ => "rejected: prerequisite not met",
        STATUS_REJECTED_BUSY => "rejected: busy",
        STATUS_NO_RESPONSE => "no answer (timeout)",
        STATUS_MAILBOX_WEDGED => "mailbox busy before sending (wedged)",
        _ => "unexpected status",
    }
}
