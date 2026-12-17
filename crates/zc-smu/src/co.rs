// Ported from linux-corecycler src/corecycler/smu/driver.py (GPL-3.0-or-later).
//! Per-core Curve Optimizer through the SMU mailbox ([`CoControl`]).
//!
//! CO values written here are volatile: they live in SMU SRAM until the next reset and
//! never touch the BIOS settings. Every write is read back (invariant I7: a mismatch is
//! [`HwError::Readback`]).

use std::collections::BTreeMap;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::OnceLock;

use zc_core::{CoControl, CoOffset, CoreId, HwError};
use zc_hw::{Codename, HwTopology, SmnAccess};

use crate::commands::{
    CMD_GET_SMU_VERSION, CommandSet, MailboxAddrs, MailboxKind, NOT_ANALYSED, co_vetted,
    command_set, decode_co_arg, encode_co_arg, mailbox_addrs,
};
use crate::coremap::{SlotAddr, build_core_map};
use crate::mailbox::{DEFAULT_POLL_ATTEMPTS, SMU_ARGS, send};

mod shaper;
pub use shaper::{CURVE_SHAPER_RANGE, CurveShaperTier};

/// SMU firmware version word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmuVersion(pub u32);

impl fmt::Display for SmuVersion {
    /// ryzen_smu drv.c `ryzen_smu_get_version`: four parts when the top byte is set.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = self.0;
        let b = |shift: u32| (v >> shift) & 0xFF;
        if v & 0xFF00_0000 != 0 {
            write!(f, "{}.{}.{}.{}", b(24), b(16), b(8), b(0))
        } else {
            write!(f, "{}.{}.{}", b(16), b(8), b(0))
        }
    }
}

/// Curve Optimizer control of one CPU.
#[derive(Debug)]
pub struct SmuCo<S> {
    smn: S,
    cmds: CommandSet,
    set_mb: MailboxAddrs,
    get_mb: MailboxAddrs,
    version_mb: MailboxAddrs,
    map: BTreeMap<CoreId, SlotAddr>,
    attempts: u32,
    /// Curve Shaper support once decided: the RSMU mailbox, or why not (`shaper`).
    shaper: OnceLock<Result<MailboxAddrs, String>>,
}

fn args1(arg0: u32) -> [u32; SMU_ARGS] {
    [arg0, 0, 0, 0, 0, 0]
}

impl<S: SmnAccess> SmuCo<S> {
    /// Resolves the die's commands and mailboxes and discovers the core-slot map. Refuses
    /// (`Unsupported`) an unknown die, a die without CO, a die whose SMU zencurve has not
    /// vetted ([`co_vetted`]; before any SMN access), or an unresolvable core map (I7).
    pub fn new(smn: S, hw: &HwTopology) -> Result<Self, HwError> {
        let t = &hw.topology;
        let codename = hw.codename.ok_or_else(|| {
            HwError::Unsupported(format!(
                "unknown CPU (family {:#x}, model {:#x}, {:?}): no verified SMU command table",
                t.family, t.model, t.cpu_model
            ))
        })?;
        let cmds = command_set(codename).ok_or_else(|| {
            HwError::Unsupported(format!(
                "{codename} ({}) has no Curve Optimizer",
                t.cpu_model
            ))
        })?;
        if !co_vetted(codename) {
            return Err(HwError::Unsupported(format!("{codename}: {NOT_ANALYSED}")));
        }
        let mb = |kind: MailboxKind| {
            mailbox_addrs(codename, kind).ok_or_else(|| {
                HwError::Unsupported(format!(
                    "no verified {kind:?} mailbox address for {codename}"
                ))
            })
        };
        let set_mb = mb(cmds.mailbox)?;
        let get_mb = mb(cmds.get_mailbox)?;
        let version_mb = mb(MailboxKind::Mp1).or_else(|_| mb(MailboxKind::Rsmu))?;
        let map = build_core_map(&cmds, hw, &smn)?;
        Ok(Self {
            smn,
            cmds,
            set_mb,
            get_mb,
            version_mb,
            map,
            attempts: DEFAULT_POLL_ATTEMPTS,
            shaper: OnceLock::new(),
        })
    }

    /// Response-register polls per command before it counts as timed out.
    pub fn with_poll_attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts;
        self
    }

    pub fn commands(&self) -> &CommandSet {
        &self.cmds
    }

    /// BIOS core -> physical SMU slot.
    pub fn core_map(&self) -> &BTreeMap<CoreId, SlotAddr> {
        &self.map
    }

    /// Firmware version (MP1 mailbox where the die has one, as ryzen_smu does).
    pub fn smu_version(&self) -> Result<SmuVersion, HwError> {
        let out = send(
            &self.smn,
            self.version_mb,
            CMD_GET_SMU_VERSION,
            args1(1),
            self.attempts,
        )?;
        // ryzen_smu treats 0..=0xFF as a failed query.
        if out[0] <= 0xFF {
            return Err(HwError::Other(format!(
                "implausible SMU version word {:#x}",
                out[0]
            )));
        }
        Ok(SmuVersion(out[0]))
    }

    /// The fused maximum boost frequency (Fmax) in MHz, without the owner's boost override:
    /// 25 MHz × bits 26:19 of SMN 0x0005D584. BIOS 3854 (DXE AC991242 `sub_21A8`) programs
    /// its boost limit as exactly that plus the override offset (target/re/curve-shaper.md
    /// §3d). One SMN read, no SMU message. Raphael only, like the PBO getters; elsewhere
    /// `Unsupported`.
    pub fn fused_fmax_mhz(&self) -> Result<u32, HwError> {
        const FMAX_FUSE: u32 = 0x0005_D584;
        if self.cmds.codename != Codename::Zen4Raphael {
            return Err(HwError::Unsupported(
                "zencurve reads the fused boost frequency only on Ryzen 7000 (Raphael) CPUs."
                    .into(),
            ));
        }
        let raw = self.smn.read(FMAX_FUSE)?;
        let steps = (raw >> 19) & 0xFF;
        // All ones is what the kernel's SMN read gives for a register it cannot read.
        if raw == u32::MAX || steps == 0 {
            return Err(HwError::Other(format!(
                "the Fmax fuse (SMN {FMAX_FUSE:#x}) reads {raw:#010x}, which holds no frequency"
            )));
        }
        Ok(25 * steps)
    }

    fn addr(&self, core: CoreId) -> Result<SlotAddr, HwError> {
        self.map
            .get(&core)
            .copied()
            .ok_or_else(|| HwError::Other(format!("{core} is not a core of this CPU")))
    }
}

impl<S: SmnAccess> CoControl for SmuCo<S> {
    fn range(&self) -> RangeInclusive<CoOffset> {
        self.cmds.co_range.clone()
    }

    fn get(&self, core: CoreId) -> Result<CoOffset, HwError> {
        let a = self.addr(core)?;
        let mut arg = encode_co_arg(a.ccd, a.slot, 0);
        if self.cmds.get_by_slot {
            if arg >> 24 != 0 {
                return Err(HwError::Unsupported(format!(
                    "{} reads CO by bare slot, which cannot address CCD {} ({core})",
                    self.cmds.codename, a.ccd
                )));
            }
            arg >>= 20;
        }
        let out = send(
            &self.smn,
            self.get_mb,
            self.cmds.get_co,
            args1(arg),
            self.attempts,
        )?;
        Ok(decode_co_arg(out[0]))
    }

    fn set(&self, core: CoreId, offset: CoOffset) -> Result<(), HwError> {
        if !self.cmds.co_range.contains(&offset) {
            return Err(HwError::OutOfRange(offset));
        }
        let a = self.addr(core)?;
        // The SMU must answer a read of this core first: Raphael's write handler checks only
        // the CCD and hands a core that does not exist to the CCD as is (effect unknown),
        // while its read refuses such a core (see `commands::raphael_class`).
        self.get(core)?;
        send(
            &self.smn,
            self.set_mb,
            self.cmds.set_co,
            args1(encode_co_arg(a.ccd, a.slot, offset)),
            self.attempts,
        )?;
        let read = self.get(core)?;
        if read != offset {
            tracing::error!(%core, wrote = offset, read, "CO read-back mismatch");
            return Err(HwError::Readback {
                core,
                wrote: offset,
                read,
            });
        }
        tracing::info!(%core, offset, ccd = a.ccd, slot = a.slot, "CO set (verified)");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulator::{Fault, SmuEmulator};
    use crate::testutil::hw_topology;
    use zc_core::smu_status::{STATUS_FAILED, STATUS_NO_RESPONSE, STATUS_REJECTED_PREREQ};
    use zc_hw::Codename;
    use zc_hw::smn::SmnOp;

    fn one_ccd(codename: Codename) -> Result<SmuCo<SmuEmulator>, HwError> {
        let cores: Vec<(u32, u8)> = (0..8).map(|c| (c, 0)).collect();
        Ok(SmuCo::new(
            SmuEmulator::new(codename)?,
            &hw_topology(codename, &cores, true),
        )?
        .with_poll_attempts(32))
    }

    #[test]
    fn set_get_read_back_per_generation() -> Result<(), HwError> {
        // (die, set mailbox, get mailbox, set id, get id, expected get argument for core 3)
        let cases = [
            (
                Codename::Zen3Vermeer,
                MailboxKind::Mp1,
                MailboxKind::Mp1,
                0x35,
                0x48,
                0x0030_0000,
            ),
            (
                Codename::Zen3Cezanne,
                MailboxKind::Mp1,
                MailboxKind::Rsmu,
                0x54,
                0xC3,
                3,
            ),
            (
                Codename::Zen4Raphael,
                MailboxKind::Rsmu,
                MailboxKind::Rsmu,
                0x06,
                0xD5,
                0x0030_0000,
            ),
            (
                Codename::Zen5GraniteRidge,
                MailboxKind::Rsmu,
                MailboxKind::Rsmu,
                0x06,
                0xD5,
                0x0030_0000,
            ),
        ];
        for (codename, set_mb, get_mb, set_id, get_id, get_arg) in cases {
            let co = one_ccd(codename)?;
            co.set(CoreId(3), -20)?;
            let emu = &co.smn;
            assert_eq!(emu.co(0, 3), -20, "{codename}");
            assert_eq!(emu.co(0, 2), 0, "{codename}: neighbours untouched");
            assert_eq!(co.get(CoreId(3))?, -20, "{codename}");
            let sent = emu.sent();
            let [first, set, get, ..] = sent.as_slice() else {
                panic!("{codename}: {sent:?}")
            };
            assert_eq!(
                (first.mailbox, first.cmd, first.args[0]),
                (get_mb, get_id, get_arg),
                "{codename}: the core is read before it is written"
            );
            assert_eq!(
                (set.mailbox, set.cmd, set.args[0]),
                (set_mb, set_id, 0x0030_FFEC),
                "{codename}"
            );
            assert_eq!(
                (get.mailbox, get.cmd, get.args[0]),
                (get_mb, get_id, get_arg),
                "{codename}"
            );
        }
        Ok(())
    }

    /// The kernel debugfs turns an all-ones read into ENODEV; a CO of -1 reads back as the
    /// sign-extended 0xFFFFFFFF and must still round-trip.
    #[test]
    fn minus_one_round_trips_through_the_kernel_debugfs() -> Result<(), HwError> {
        use std::sync::Arc;
        use zc_hw::smn::{DebugfsSmn, KernelSmnFiles};
        let emu = Arc::new(SmuEmulator::new(Codename::Zen4Raphael)?);
        let locks = tempfile::tempdir()?;
        let smn = DebugfsSmn::with_files(Box::new(KernelSmnFiles::new(emu.clone())), locks.path())?;
        let cores: Vec<(u32, u8)> = (0..8).map(|c| (c, 0)).collect();
        let co = SmuCo::new(smn, &hw_topology(Codename::Zen4Raphael, &cores, true))?
            .with_poll_attempts(32);
        co.set(CoreId(2), -1)?;
        assert_eq!(emu.co(0, 2), -1);
        assert_eq!(co.get(CoreId(2))?, -1);
        Ok(())
    }

    #[test]
    fn reads_the_offsets_the_bios_applied() -> Result<(), HwError> {
        let co = one_ccd(Codename::Zen4Raphael)?;
        co.smn.preset_co(0, 5, -12);
        assert_eq!(co.get(CoreId(5))?, -12);
        assert_eq!(co.get(CoreId(4))?, 0);
        Ok(())
    }

    #[test]
    fn harvested_two_ccd_writes_land_on_physical_slots() -> Result<(), HwError> {
        let cores = [
            (0, 0),
            (1, 0),
            (2, 0),
            (4, 0),
            (5, 0),
            (6, 0),
            (8, 1),
            (9, 1),
            (10, 1),
            (12, 1),
            (13, 1),
            (15, 1),
        ];
        let hw = hw_topology(Codename::Zen4Raphael, &cores, true);
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?
            .with_live_slots(&[(0, &[0, 1, 2, 4, 5, 6]), (1, &[0, 1, 2, 4, 5, 7])]);
        let co = SmuCo::new(emu, &hw)?.with_poll_attempts(32);
        co.set(CoreId(3), -7)?;
        co.set(CoreId(6), -15)?;
        co.set(CoreId(11), -30)?;
        assert_eq!(
            (co.smn.co(0, 4), co.smn.co(1, 0), co.smn.co(1, 7)),
            (-7, -15, -30)
        );
        assert_eq!(co.smn.co(0, 3), 0, "the fused-off slot is never written");
        let words: Vec<u32> = co
            .smn
            .sent()
            .iter()
            .filter(|c| c.cmd == 0x06)
            .map(|c| c.args[0])
            .collect();
        assert_eq!(words, vec![0x0040_FFF9, 0x1000_FFF1, 0x1070_FFE2]);
        Ok(())
    }

    #[test]
    fn renumbered_5600x_writes_through_the_fuse_map() -> Result<(), HwError> {
        let cores: Vec<(u32, u8)> = (0..6).map(|c| (c, 0)).collect();
        let hw = hw_topology(Codename::Zen3Vermeer, &cores, true);
        let emu =
            SmuEmulator::new(Codename::Zen3Vermeer)?.with_live_slots(&[(0, &[0, 1, 4, 5, 6, 7])]);
        let co = SmuCo::new(emu, &hw)?.with_poll_attempts(32);
        co.set(CoreId(2), -10)?;
        assert_eq!(co.smn.co(0, 4), -10);
        assert_eq!(co.get(CoreId(2))?, -10);
        Ok(())
    }

    #[test]
    fn out_of_range_is_refused_before_any_smn_access() -> Result<(), HwError> {
        for (codename, bad) in [
            (Codename::Zen4Raphael, -51),
            (Codename::Zen4Raphael, 31),
            (Codename::Zen5GraniteRidge, 11),
            (Codename::Zen3Vermeer, -31),
        ] {
            let co = one_ccd(codename)?;
            assert!(
                matches!(co.set(CoreId(0), bad), Err(HwError::OutOfRange(v)) if v == bad),
                "{codename} {bad}"
            );
            assert!(co.smn.ops().is_empty());
        }
        assert_eq!(one_ccd(Codename::Zen4Raphael)?.range(), -50..=30);
        assert_eq!(one_ccd(Codename::Zen5GraniteRidge)?.range(), -50..=10);
        assert_eq!(one_ccd(Codename::Zen3Vermeer)?.range(), -30..=30);
        Ok(())
    }

    #[test]
    fn ignored_write_is_a_readback_mismatch() -> Result<(), HwError> {
        let co = one_ccd(Codename::Zen4Raphael)?;
        co.smn.preset_co(0, 1, -4);
        co.smn.inject(Fault::IgnoreCoWrites);
        let err = co.set(CoreId(1), -25).err();
        assert!(
            matches!(
                err,
                Some(HwError::Readback {
                    core: CoreId(1),
                    wrote: -25,
                    read: -4
                })
            ),
            "{err:?}"
        );
        Ok(())
    }

    #[test]
    fn smu_failures_surface_as_smu_errors() -> Result<(), HwError> {
        let co = one_ccd(Codename::Zen4Raphael)?;
        co.smn.inject(Fault::Status(STATUS_REJECTED_PREREQ));
        assert!(matches!(
            co.set(CoreId(0), -5),
            Err(HwError::Smu {
                cmd: 0xD5,
                status: STATUS_REJECTED_PREREQ
            })
        ));
        assert!(matches!(
            co.get(CoreId(0)),
            Err(HwError::Smu {
                cmd: 0xD5,
                status: STATUS_REJECTED_PREREQ
            })
        ));

        let co = one_ccd(Codename::Zen5GraniteRidge)?;
        co.smn.inject(Fault::NoResponse);
        assert!(matches!(
            co.set(CoreId(0), -5),
            Err(HwError::Smu {
                cmd: 0xD5,
                status: STATUS_NO_RESPONSE
            })
        ));
        Ok(())
    }

    /// Raphael's write handler does not check that the core exists; its read does. A core the
    /// SMU does not confirm is never written, even when the topology claims it.
    #[test]
    fn a_core_the_smu_does_not_confirm_is_never_written() -> Result<(), HwError> {
        let cores: Vec<(u32, u8)> = (0..8).map(|c| (c, 0)).collect();
        let hw = hw_topology(Codename::Zen4Raphael, &cores, true);
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?
            .with_live_slots(&[(0, &[0, 1, 2, 3, 4, 5, 6])]);
        let co = SmuCo::new(emu, &hw)?.with_poll_attempts(32);
        assert!(matches!(
            co.set(CoreId(7), -5),
            Err(HwError::Smu {
                cmd: 0xD5,
                status: STATUS_FAILED
            })
        ));
        assert!(co.smn.sent().iter().all(|c| c.cmd != 0x06));
        co.set(CoreId(6), -5)?;
        assert_eq!(co.smn.co(0, 6), -5);
        Ok(())
    }

    /// A die whose SMU is not vetted is refused before any SMN access, although its
    /// ZenStates-Core table exists.
    #[test]
    fn a_refused_die_sends_nothing() -> Result<(), HwError> {
        let cores: Vec<(u32, u8)> = (0..8).map(|c| (c, 0)).collect();
        for codename in [
            Codename::Zen3Chagall,
            Codename::Zen3Rembrandt,
            Codename::Zen3dWarhol,
            Codename::Zen4Phoenix,
            Codename::Zen4Phoenix2,
            Codename::Zen4StormPeak,
            Codename::Zen5StrixPoint,
            Codename::Zen5StrixHalo,
            Codename::Zen5ShimadaPeak,
        ] {
            let emu = SmuEmulator::new(codename)?;
            let co = SmuCo::new(&emu, &hw_topology(codename, &cores, true));
            assert!(
                matches!(&co, Err(HwError::Unsupported(m)) if m.contains(NOT_ANALYSED)),
                "{codename}"
            );
            assert!(emu.ops().is_empty(), "{codename}");
        }
        Ok(())
    }

    #[test]
    fn unknown_core_is_refused_without_traffic() -> Result<(), HwError> {
        let co = one_ccd(Codename::Zen4Raphael)?;
        assert!(co.set(CoreId(8), -5).is_err());
        assert!(co.get(CoreId(8)).is_err());
        assert!(!co.smn.ops().iter().any(|op| matches!(op, SmnOp::Write(..))));
        Ok(())
    }

    #[test]
    fn version_query_and_formatting() -> Result<(), HwError> {
        let co = one_ccd(Codename::Zen4Raphael)?;
        let v = co.smu_version()?;
        assert_eq!(v.to_string(), "4.84.4.0");
        let sent = co.smn.sent();
        assert_eq!(
            sent.first().map(|c| (c.mailbox, c.cmd, c.args[0])),
            Some((MailboxKind::Mp1, 0x02, 1))
        );
        assert_eq!(SmuVersion(0x0025_3B00).to_string(), "37.59.0");
        co.smn.set_version(0xFE);
        assert!(co.smu_version().is_err());
        Ok(())
    }

    #[test]
    fn fused_fmax_is_one_fuse_read_on_raphael_only() -> Result<(), HwError> {
        let co = one_ccd(Codename::Zen4Raphael)?;
        // 222 steps of 25 MHz in bits 26:19, set bits on both sides.
        co.smn
            .preset_reg(0x0005_D584, (222 << 19) | 0x8000_0000 | 0x7_FFFF);
        let before = co.smn.ops().len();
        assert_eq!(co.fused_fmax_mhz()?, 5550);
        assert!(matches!(
            co.smn.ops().get(before..),
            Some([SmnOp::Read(0x0005_D584)])
        ));
        co.smn.preset_reg(0x0005_D584, u32::MAX);
        assert!(matches!(co.fused_fmax_mhz(), Err(HwError::Other(_))));

        let other = one_ccd(Codename::Zen5GraniteRidge)?;
        let before = other.smn.ops().len();
        assert!(matches!(
            other.fused_fmax_mhz(),
            Err(HwError::Unsupported(_))
        ));
        assert_eq!(other.smn.ops().len(), before);
        Ok(())
    }

    #[test]
    fn unknown_or_co_less_dies_are_refused() -> Result<(), HwError> {
        let mut hw = hw_topology(Codename::Zen4Raphael, &[(0, 0)], true);
        hw.codename = None;
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?;
        assert!(matches!(
            SmuCo::new(&emu, &hw),
            Err(HwError::Unsupported(_))
        ));
        hw.codename = Some(Codename::Zen2Matisse);
        assert!(
            matches!(SmuCo::new(&emu, &hw), Err(HwError::Unsupported(m)) if m.contains("no Curve Optimizer"))
        );
        Ok(())
    }
}
