//! A fake SMU behind an emulated SMN space, for tests: answers the mailbox protocol of a
//! given die, holds per-slot Curve Optimizer values and the core-disable fuses, and injects
//! faults (no response, failure status, ignored writes, SMN I/O errors).
//!
//! Which slots exist is the fuse map ([`SmuEmulator::with_live_slots`]). The CO read differs
//! per firmware, and the emulator follows it: on Vermeer (upstream issue #11) it answers on
//! every in-range slot, fused-off ones included; Raphael's firmware 4.84.4.0 (disassembled)
//! answers status 0xFF without data for a core outside the CCD's present mask, and its
//! per-core write checks only that the CCD is present. Raphael is emulated that way, every
//! other die like Vermeer.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard};

use zc_core::{CoOffset, HwError};
use zc_hw::Codename;
use zc_hw::SmnAccess;
use zc_hw::smn::SmnOp;

use crate::commands::{
    CCD_FUSE_SHIFT, CMD_GET_SMU_VERSION, CommandSet, MailboxAddrs, MailboxKind, command_set,
    decode_co_arg, mailbox_addrs,
};
use crate::mailbox::SMU_ARGS;
use zc_core::smu_status::{STATUS_FAILED, STATUS_OK, STATUS_UNKNOWN_CMD};

/// Version the emulator reports by default: 4.84.4.0, what ryzen_smu printed on the target
/// 7700X ("SMU v4.84.4.0").
pub const DEFAULT_VERSION: u32 = 0x0454_0400;

/// Injected misbehaviour; stays until [`SmuEmulator::clear_fault`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// Commands are accepted but never answered (response register stays 0).
    NoResponse,
    /// Every command is answered with this status.
    Status(u32),
    /// Per-core CO writes are acknowledged OK but not applied.
    IgnoreCoWrites,
    /// Every SMN access fails.
    SmnIo,
}

/// A command the emulated SMU received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentCommand {
    pub mailbox: MailboxKind,
    pub cmd: u32,
    pub args: [u32; SMU_ARGS],
}

#[derive(Debug)]
struct State {
    regs: HashMap<u32, u32>,
    /// Per (ccd, slot); 0 where never written.
    co: BTreeMap<(u8, u8), CoOffset>,
    /// Live physical slots per CCD; a CCD absent here has an unreadable fuse.
    live: BTreeMap<u8, BTreeSet<u8>>,
    version: u32,
    fault: Fault,
    ops: Vec<SmnOp>,
    sent: Vec<SentCommand>,
    fuse_reads: Vec<u32>,
    /// Answers to other (read-only) commands, e.g. the PBO queries; any other command is
    /// unknown (status 0xFE).
    queries: HashMap<(MailboxKind, u32), [u32; SMU_ARGS]>,
}

#[derive(Debug)]
pub struct SmuEmulator {
    cmds: CommandSet,
    mailboxes: Vec<(MailboxKind, MailboxAddrs)>,
    state: Mutex<State>,
}

/// Bits outside the 8-bit slot field, to prove the reader masks them.
const FUSE_NOISE: u32 = 0xA5;

impl SmuEmulator {
    /// An idle SMU of `codename` with all 8 slots of CCD 0 live and every CO at 0.
    pub fn new(codename: Codename) -> Result<Self, HwError> {
        let cmds = command_set(codename)
            .ok_or_else(|| HwError::Unsupported(format!("{codename} has no Curve Optimizer")))?;
        let mut mailboxes = Vec::new();
        let mut regs = HashMap::new();
        for kind in [MailboxKind::Rsmu, MailboxKind::Mp1] {
            if let Some(a) = mailbox_addrs(codename, kind) {
                regs.insert(a.rsp, STATUS_OK);
                mailboxes.push((kind, a));
            }
        }
        let live = BTreeMap::from([(0u8, (0..8).collect())]);
        Ok(Self {
            cmds,
            mailboxes,
            state: Mutex::new(State {
                regs,
                co: BTreeMap::new(),
                live,
                version: DEFAULT_VERSION,
                fault: Fault::None,
                ops: Vec::new(),
                sent: Vec::new(),
                fuse_reads: Vec::new(),
                queries: HashMap::new(),
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Replaces the fuse map: `live[ccd]` = live physical slots. CCDs not listed have no
    /// readable fuse.
    pub fn with_live_slots(self, live: &[(u8, &[u8])]) -> Self {
        self.state().live = live
            .iter()
            .map(|(ccd, slots)| (*ccd, slots.iter().copied().collect()))
            .collect();
        self
    }

    pub fn commands_set(&self) -> &CommandSet {
        &self.cmds
    }
    pub fn version(&self) -> u32 {
        self.state().version
    }
    pub fn set_version(&self, v: u32) {
        self.state().version = v;
    }
    pub fn inject(&self, fault: Fault) {
        self.state().fault = fault;
    }
    pub fn clear_fault(&self) {
        self.state().fault = Fault::None;
    }
    /// The stored offset of a physical slot.
    pub fn co(&self, ccd: u8, slot: u8) -> CoOffset {
        let s = self.state();
        s.co.get(&(ccd, slot)).copied().unwrap_or(0)
    }
    /// Sets a slot as firmware (BIOS) would have.
    pub fn preset_co(&self, ccd: u8, slot: u8, value: CoOffset) {
        self.state().co.insert((ccd, slot), value);
    }
    /// Answers `cmd` on `mailbox` with `words` (status OK) from now on.
    pub fn answer_query(&self, mailbox: MailboxKind, cmd: u32, words: [u32; SMU_ARGS]) {
        self.state().queries.insert((mailbox, cmd), words);
    }
    /// Sets a plain register (e.g. the CCD fuses) without recording an access.
    pub fn preset_reg(&self, addr: u32, val: u32) {
        self.state().regs.insert(addr, val);
    }
    /// Every SMN access so far, in order.
    pub fn ops(&self) -> Vec<SmnOp> {
        self.state().ops.clone()
    }
    /// Every command the SMU received, in order.
    pub fn sent(&self) -> Vec<SentCommand> {
        self.state().sent.clone()
    }
    /// Fuse addresses read so far.
    pub fn fuse_reads(&self) -> Vec<u32> {
        self.state().fuse_reads.clone()
    }

    /// The CCD whose fuse sits at `addr`, if `addr` is a fuse address.
    fn fuse_ccd(&self, addr: u32) -> Option<u8> {
        let fuse = self.cmds.core_fuse?;
        let diff = addr.checked_sub(fuse.addr)?;
        if diff & ((1 << CCD_FUSE_SHIFT) - 1) != 0 {
            return None;
        }
        let ccd = diff >> CCD_FUSE_SHIFT;
        if fuse.die_wide && ccd != 0 {
            return None;
        }
        u8::try_from(ccd).ok().filter(|c| *c < 16)
    }

    fn execute(&self, s: &mut State, kind: MailboxKind, a: MailboxAddrs, cmd: u32) {
        let mut args = [0u32; SMU_ARGS];
        for (i, slot) in (0u32..).zip(args.iter_mut()) {
            *slot = s.regs.get(&(a.args + 4 * i)).copied().unwrap_or(0);
        }
        s.sent.push(SentCommand {
            mailbox: kind,
            cmd,
            args,
        });
        let status = match s.fault {
            Fault::NoResponse => return,
            Fault::Status(st) => st,
            Fault::None | Fault::IgnoreCoWrites | Fault::SmnIo => self
                .answer(s, kind, cmd, &mut args)
                .unwrap_or(STATUS_UNKNOWN_CMD),
        };
        if status == STATUS_OK {
            for (i, v) in (0u32..).zip(args) {
                s.regs.insert(a.args + 4 * i, v);
            }
        }
        s.regs.insert(a.rsp, status);
    }

    /// `None` = unknown command on this mailbox.
    fn answer(
        &self,
        s: &mut State,
        kind: MailboxKind,
        cmd: u32,
        args: &mut [u32; SMU_ARGS],
    ) -> Option<u32> {
        let c = &self.cmds;
        let packed = |arg: u32| -> (u8, u8) {
            #[allow(clippy::cast_possible_truncation)]
            ((((arg >> 28) & 0xF) as u8), (((arg >> 20) & 0xF) as u8))
        };
        // Raphael firmware 4.84.4.0: presence checks of handlers 0x29FFC / 0x2A080.
        let raphael = c.codename == Codename::Zen4Raphael;
        if cmd == CMD_GET_SMU_VERSION {
            args[0] = s.version;
        } else if kind == c.mailbox && cmd == c.set_co {
            let (ccd, slot) = packed(args[0]);
            if raphael && !s.live.contains_key(&ccd) {
                return Some(STATUS_FAILED);
            }
            if s.fault != Fault::IgnoreCoWrites {
                s.co.insert((ccd, slot), decode_co_arg(args[0]));
            }
        } else if kind == c.get_mailbox && cmd == c.get_co {
            let (ccd, slot) = if c.get_by_slot {
                (0, u8::try_from(args[0] & 0xF).unwrap_or(0))
            } else {
                packed(args[0])
            };
            if raphael && !s.live.get(&ccd).is_some_and(|l| l.contains(&slot)) {
                return Some(STATUS_FAILED);
            }
            let v = s.co.get(&(ccd, slot)).copied().unwrap_or(0);
            // Sign-extended 32-bit answer; readers decode the low 16 bits.
            args[0] = v.cast_unsigned();
        } else {
            // Any other command is unknown unless a test gave it an answer.
            *args = *s.queries.get(&(kind, cmd))?;
        }
        Some(STATUS_OK)
    }
}

impl SmnAccess for SmuEmulator {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        let mut s = self.state();
        s.ops.push(SmnOp::Read(addr));
        if s.fault == Fault::SmnIo {
            return Err(HwError::Io(std::io::Error::other(format!(
                "SMN read {addr:#010x}: no such device"
            ))));
        }
        if let (Some(ccd), Some(fuse)) = (self.fuse_ccd(addr), self.cmds.core_fuse) {
            s.fuse_reads.push(addr);
            let Some(live) = s.live.get(&ccd) else {
                return Err(HwError::Io(std::io::Error::other(format!(
                    "SMN read {addr:#010x}: no such device"
                ))));
            };
            let disabled: u32 = (0u8..8)
                .filter(|slot| !live.contains(slot))
                .map(|slot| 1u32 << slot)
                .sum();
            let noise = FUSE_NOISE.checked_shl(fuse.shift + 8).unwrap_or(0);
            return Ok((disabled << fuse.shift) | noise);
        }
        Ok(s.regs.get(&addr).copied().unwrap_or(0))
    }

    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        let mut s = self.state();
        s.ops.push(SmnOp::Write(addr, val));
        if s.fault == Fault::SmnIo {
            return Err(HwError::Io(std::io::Error::other(format!(
                "SMN write {addr:#010x}: no such device"
            ))));
        }
        s.regs.insert(addr, val);
        if let Some((kind, a)) = self.mailboxes.iter().find(|(_, a)| a.cmd == addr).copied() {
            self.execute(&mut s, kind, a, val);
        }
        Ok(())
    }
}
