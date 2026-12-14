//! The SMU mailbox protocol over SMN.
//!
//! Sequence and status codes are facts from ryzen_smu (amkillam fork, rev
//! d2983668300dd2a598e5a7dc40e71ce0678cc270) `smu.c` `smu_send_command` and `smu.h`
//! `enum smu_return_val` <https://github.com/amkillam/ryzen_smu/blob/d2983668300dd2a598e5a7dc40e71ce0678cc270/smu.h>,
//! matching ZenStates-Core `Hardware/SMU.cs` `SendSmuCommand` / `enum Status`
//! <https://github.com/irusanov/ZenStates-Core/blob/aeeabc00b48456e0bf4013667a542c2352ffec58/Hardware/SMU.cs>:
//!
//! 1. wait until the response register is non-zero (the previous command finished),
//! 2. write 0 to the response register,
//! 3. write the six argument registers (`args + 4*i`),
//! 4. write the message id to the command register,
//! 5. wait until the response register is non-zero,
//! 6. anything but OK (0x01) is the command's failure status,
//! 7. read the six argument registers back.

use std::sync::Mutex;

use zc_core::HwError;
use zc_hw::SmnAccess;

use crate::commands::MailboxAddrs;

/// Number of 32-bit argument registers. [RS] smu.h `SMU_REQ_MAX_ARGS 6`.
pub const SMU_ARGS: usize = 6;

/// Response codes the SMU writes. [RS] smu.h `enum smu_return_val`; [ZS] SMU.cs `enum Status`.
pub const STATUS_OK: u32 = 0x01;
pub const STATUS_FAILED: u32 = 0xFF;
pub const STATUS_UNKNOWN_CMD: u32 = 0xFE;
pub const STATUS_REJECTED_PREREQ: u32 = 0xFD;
pub const STATUS_REJECTED_BUSY: u32 = 0xFC;
/// No response: the response register stayed 0 for every poll ([`HwError::Smu`] carries 0).
pub const STATUS_NO_RESPONSE: u32 = 0x00;

/// Response-register polls before a command counts as timed out.
/// [RS] drv.c `smu_timeout_attempts = 8192`; [ZS] SMU.cs `SMU_TIMEOUT = 8192`.
pub const DEFAULT_POLL_ATTEMPTS: u32 = 8192;

/// Human name of a response code.
pub fn status_name(status: u32) -> &'static str {
    match status {
        STATUS_OK => "ok",
        STATUS_FAILED => "failed",
        STATUS_UNKNOWN_CMD => "unknown command",
        STATUS_REJECTED_PREREQ => "rejected: prerequisite not met",
        STATUS_REJECTED_BUSY => "rejected: busy",
        STATUS_NO_RESPONSE => "no response (timeout)",
        _ => "unexpected status",
    }
}

/// One command at a time per process (the SMN debugfs lock only covers single register
/// accesses; a mailbox transaction spans many). [RS] smu.c `amd_smu_mutex`.
static TRANSACTION: Mutex<()> = Mutex::new(());

/// Polls the response register until it is non-zero; `Ok(0)` after `attempts` zero reads.
fn wait_response(smn: &dyn SmnAccess, rsp: u32, attempts: u32) -> Result<u32, HwError> {
    for _ in 0..attempts.max(1) {
        let v = smn.read(rsp)?;
        if v != 0 {
            return Ok(v);
        }
    }
    Ok(0)
}

/// Sends `cmd` with `args` to the mailbox at `addrs`; returns the six argument words the SMU
/// left behind. Failure statuses and timeouts are [`HwError::Smu`], SMN failures propagate.
pub fn send(
    smn: &dyn SmnAccess,
    addrs: MailboxAddrs,
    cmd: u32,
    args: [u32; SMU_ARGS],
    attempts: u32,
) -> Result<[u32; SMU_ARGS], HwError> {
    let _tx = TRANSACTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // 1. The previous command must have finished.
    if wait_response(smn, addrs.rsp, attempts)? == 0 {
        tracing::warn!(cmd, "SMU mailbox busy: previous command never completed");
        return Err(HwError::Smu {
            cmd,
            status: STATUS_NO_RESPONSE,
        });
    }
    // 2-4. Clear the response, load the arguments, fire.
    smn.write(addrs.rsp, 0)?;
    for (i, arg) in (0u32..).zip(args) {
        smn.write(addrs.args + 4 * i, arg)?;
    }
    smn.write(addrs.cmd, cmd)?;
    // 5-6. Wait for the answer.
    let status = wait_response(smn, addrs.rsp, attempts)?;
    if status != STATUS_OK {
        tracing::warn!(cmd, status, "SMU command failed: {}", status_name(status));
        return Err(HwError::Smu { cmd, status });
    }
    // 7. Results.
    let mut out = [0u32; SMU_ARGS];
    for (i, slot) in (0u32..).zip(out.iter_mut()) {
        *slot = smn.read(addrs.args + 4 * i)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{MailboxKind, mailbox_addrs};
    use crate::emulator::{Fault, SmuEmulator};
    use zc_hw::Codename;
    use zc_hw::smn::SmnOp;

    fn raphael() -> Result<(SmuEmulator, MailboxAddrs), HwError> {
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?;
        let addrs = mailbox_addrs(Codename::Zen4Raphael, MailboxKind::Rsmu)
            .ok_or_else(|| HwError::Other("no RSMU".into()))?;
        Ok((emu, addrs))
    }

    #[test]
    fn sequence_follows_the_protocol() -> Result<(), HwError> {
        let (emu, a) = raphael()?;
        let out = send(&emu, a, 0x02, [1, 0, 0, 0, 0, 0], 16)?;
        assert_eq!(out[0], emu.version());
        let ops = emu.ops();
        let expect = vec![
            SmnOp::Read(a.rsp),
            SmnOp::Write(a.rsp, 0),
            SmnOp::Write(a.args, 1),
            SmnOp::Write(a.args + 4, 0),
            SmnOp::Write(a.args + 8, 0),
            SmnOp::Write(a.args + 12, 0),
            SmnOp::Write(a.args + 16, 0),
            SmnOp::Write(a.args + 20, 0),
            SmnOp::Write(a.cmd, 0x02),
            SmnOp::Read(a.rsp),
            SmnOp::Read(a.args),
            SmnOp::Read(a.args + 4),
            SmnOp::Read(a.args + 8),
            SmnOp::Read(a.args + 12),
            SmnOp::Read(a.args + 16),
            SmnOp::Read(a.args + 20),
        ];
        assert_eq!(ops, expect);
        Ok(())
    }

    #[test]
    fn no_answer_times_out_after_the_poll_budget() -> Result<(), HwError> {
        let (emu, a) = raphael()?;
        emu.inject(Fault::NoResponse);
        let err = send(&emu, a, 0xD5, [0; 6], 50).err();
        assert!(
            matches!(
                err,
                Some(HwError::Smu {
                    cmd: 0xD5,
                    status: STATUS_NO_RESPONSE
                })
            ),
            "{err:?}"
        );
        let polls = emu
            .ops()
            .iter()
            .filter(|op| **op == SmnOp::Read(a.rsp))
            .count();
        assert_eq!(polls, 1 + 50, "one ready check, then the full budget");
        // The next command finds the mailbox still busy and does not write anything.
        let before = emu.ops().len();
        let err = send(&emu, a, 0xD5, [0; 6], 20).err();
        assert!(matches!(
            err,
            Some(HwError::Smu {
                status: STATUS_NO_RESPONSE,
                ..
            })
        ));
        assert!(
            emu.ops()[before..]
                .iter()
                .all(|op| matches!(op, SmnOp::Read(_)))
        );
        Ok(())
    }

    #[test]
    fn failure_statuses_are_reported_not_read_as_results() -> Result<(), HwError> {
        for status in [
            STATUS_FAILED,
            STATUS_UNKNOWN_CMD,
            STATUS_REJECTED_PREREQ,
            STATUS_REJECTED_BUSY,
        ] {
            let (emu, a) = raphael()?;
            emu.inject(Fault::Status(status));
            let err = send(&emu, a, 0x06, [0; 6], 16).err();
            assert!(
                matches!(err, Some(HwError::Smu { cmd: 0x06, status: s }) if s == status),
                "{err:?}"
            );
            assert!(
                !emu.ops().contains(&SmnOp::Read(a.args)),
                "no result read after a failure"
            );
        }
        let (emu, a) = raphael()?;
        let err = send(&emu, a, 0x77, [0; 6], 16).err();
        assert!(matches!(
            err,
            Some(HwError::Smu {
                cmd: 0x77,
                status: STATUS_UNKNOWN_CMD
            })
        ));
        Ok(())
    }

    #[test]
    fn smn_failure_propagates() -> Result<(), HwError> {
        let (emu, a) = raphael()?;
        emu.inject(Fault::SmnIo);
        assert!(matches!(
            send(&emu, a, 0x02, [1, 0, 0, 0, 0, 0], 16),
            Err(HwError::Io(_))
        ));
        Ok(())
    }
}
