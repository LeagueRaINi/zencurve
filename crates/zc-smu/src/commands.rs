// Ported from linux-corecycler src/corecycler/smu/commands.py (GPL-3.0-or-later).
//! Per-generation Curve Optimizer commands, CO argument encoding, core-disable fuses and
//! mailbox SMN addresses.
//!
//! Constants are facts taken from (cited per item):
//! - [ZS] ZenStates-Core, irusanov, rev aeeabc00b48456e0bf4013667a542c2352ffec58:
//!   <https://github.com/irusanov/ZenStates-Core/tree/aeeabc00b48456e0bf4013667a542c2352ffec58>
//!   (`Hardware/Smu/Settings/*.cs`, `Hardware/Smu/Mailbox.cs`, `Cpu.cs`)
//! - [RS] ryzen_smu, amkillam fork, rev d2983668300dd2a598e5a7dc40e71ce0678cc270:
//!   <https://github.com/amkillam/ryzen_smu/blob/d2983668300dd2a598e5a7dc40e71ce0678cc270/smu.c>
//!   (`smu_init`, `smu_get_version`)
//! - [UP] linux-corecycler `smu/commands.py` (values learned on hardware by upstream).

use std::ops::RangeInclusive;

use zc_core::CoOffset;
use zc_hw::Codename;

/// Which SMU mailbox a command goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MailboxKind {
    Rsmu,
    Mp1,
}

/// SMN addresses of one mailbox: message id, response/status, first of six argument words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MailboxAddrs {
    pub cmd: u32,
    pub rsp: u32,
    pub args: u32,
}

/// RSMU on the desktop/HEDT dies: Matisse, Castle Peak, Vermeer, Chagall, Raphael, Storm
/// Peak, Granite Ridge. [RS] smu.c `smu_init` (0x3B10524/0x3B10570/0x3B10A40);
/// [ZS] Zen2Settings.cs, Zen4Settings.cs `Rsmu.SMU_ADDR_*`.
const RSMU_DESKTOP: MailboxAddrs = MailboxAddrs {
    cmd: 0x03B1_0524,
    rsp: 0x03B1_0570,
    args: 0x03B1_0A40,
};
/// RSMU on the APUs: Cezanne, Rembrandt, Phoenix/Hawk Point, Strix Point/Halo.
/// [RS] smu.c `smu_init` (0x3B10A20/0x3B10A80/0x3B10A88); [ZS] APUSettings1.cs.
const RSMU_APU: MailboxAddrs = MailboxAddrs {
    cmd: 0x03B1_0A20,
    rsp: 0x03B1_0A80,
    args: 0x03B1_0A88,
};
/// RSMU on Shimada Peak. [ZS] Zen5Settings_ShimadaPeak.cs (0x03B10924/0x03B10970/0x03B10A40).
const RSMU_SHIMADA: MailboxAddrs = MailboxAddrs {
    cmd: 0x03B1_0924,
    rsp: 0x03B1_0970,
    args: 0x03B1_0A40,
};
/// MP1 on the desktop/HEDT dies (interface v11). [RS] smu.c `smu_init`
/// (0x3B10530/0x3B1057C/0x3B109C4); [ZS] Zen3Settings.cs, Zen4Settings.cs `Mp1Smu.SMU_ADDR_*`.
const MP1_DESKTOP: MailboxAddrs = MailboxAddrs {
    cmd: 0x03B1_0530,
    rsp: 0x03B1_057C,
    args: 0x03B1_09C4,
};
/// MP1 on Cezanne (interface v12). [RS] smu.c (0x3B10528/0x3B10564/0x3B10998); [ZS] APUSettings1.cs.
const MP1_CEZANNE: MailboxAddrs = MailboxAddrs {
    cmd: 0x03B1_0528,
    rsp: 0x03B1_0564,
    args: 0x03B1_0998,
};
/// MP1 on Rembrandt, Phoenix, Hawk Point, Phoenix2 (interface v13). [RS] smu.c
/// (0x3B10528/0x3B10578/0x3B10998); [ZS] APUSettings1_Phoenix.cs.
const MP1_PHOENIX: MailboxAddrs = MailboxAddrs {
    cmd: 0x03B1_0528,
    rsp: 0x03B1_0578,
    args: 0x03B1_0998,
};
/// MP1 on Strix Point / Strix Halo. [RS] smu.c (0x3b10928/0x3b10978/0x3b10998); [ZS] APUSettings1_Strix.cs.
const MP1_STRIX: MailboxAddrs = MailboxAddrs {
    cmd: 0x03B1_0928,
    rsp: 0x03B1_0978,
    args: 0x03B1_0998,
};

/// SMN addresses of `kind` on `codename`; `None` where no source documents that mailbox
/// (Shimada Peak MP1) or the die has no CO support here (Zen 2).
pub fn mailbox_addrs(codename: Codename, kind: MailboxKind) -> Option<MailboxAddrs> {
    match (codename, kind) {
        (
            Codename::Zen2Matisse | Codename::Zen2CastlePeak,
            MailboxKind::Rsmu | MailboxKind::Mp1,
        ) => None,
        (
            Codename::Zen3Vermeer
            | Codename::Zen3Chagall
            | Codename::Zen3dWarhol
            | Codename::Zen4Raphael
            | Codename::Zen4StormPeak
            | Codename::Zen5GraniteRidge,
            MailboxKind::Rsmu,
        ) => Some(RSMU_DESKTOP),
        (
            Codename::Zen3Vermeer
            | Codename::Zen3Chagall
            | Codename::Zen3dWarhol
            | Codename::Zen4Raphael
            | Codename::Zen4StormPeak
            | Codename::Zen5GraniteRidge,
            MailboxKind::Mp1,
        ) => Some(MP1_DESKTOP),
        (
            Codename::Zen3Cezanne
            | Codename::Zen3Rembrandt
            | Codename::Zen4Phoenix
            | Codename::Zen4Phoenix2
            | Codename::Zen5StrixPoint
            | Codename::Zen5StrixHalo,
            MailboxKind::Rsmu,
        ) => Some(RSMU_APU),
        (Codename::Zen3Cezanne, MailboxKind::Mp1) => Some(MP1_CEZANNE),
        (
            Codename::Zen3Rembrandt | Codename::Zen4Phoenix | Codename::Zen4Phoenix2,
            MailboxKind::Mp1,
        ) => Some(MP1_PHOENIX),
        (Codename::Zen5StrixPoint | Codename::Zen5StrixHalo, MailboxKind::Mp1) => Some(MP1_STRIX),
        (Codename::Zen5ShimadaPeak, MailboxKind::Rsmu) => Some(RSMU_SHIMADA),
        (Codename::Zen5ShimadaPeak, MailboxKind::Mp1) => None,
    }
}

/// Firmware version query, "consistent with all platforms", argument 0 = 1.
/// [RS] smu.c `smu_get_version` (op 0x02); [ZS] Mailbox.cs `SMU_MSG_GetSmuVersion = 0x2`.
pub const CMD_GET_SMU_VERSION: u32 = 0x02;

/// SMN address of CCD 0's core-disable fuse; CCD n's sits at `addr + (n << 25)`; the 8 bits
/// from `shift` up are the fused-off physical slots (bit set = slot disabled).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreFuse {
    pub addr: u32,
    pub shift: u32,
    /// One fuse for the whole die (monolithic APU): no CCD stride, a second CCD refuses.
    pub die_wide: bool,
}

/// CCD stride of the core-disable fuses. [ZS] Cpu.cs `CCD_CORE_FUSE_STRIDE = 1u << 25`.
pub const CCD_FUSE_SHIFT: u32 = 25;

/// Vermeer/Warhol/Chagall (and Storm Peak per [UP]). [ZS] Cpu.cs `GetTopologyFuses`
/// Vermeer/Chagall/Milan `CoreFuse = 0x30081D98`.
const FUSE_ZEN3_CLASS: CoreFuse = CoreFuse {
    addr: 0x3008_1D98,
    shift: 0,
    die_wide: false,
};
/// Raphael / Dragon Range. [ZS] Cpu.cs `CoreFuse = 0x30081CD0`.
const FUSE_RAPHAEL: CoreFuse = CoreFuse {
    addr: 0x3008_1CD0,
    shift: 0,
    die_wide: false,
};
/// Granite Ridge. [ZS] Cpu.cs `CoreFuse = 0x304A03DC`.
const FUSE_GRANITE_RIDGE: CoreFuse = CoreFuse {
    addr: 0x304A_03DC,
    shift: 0,
    die_wide: false,
};
/// Cezanne: bits 18:11 of 0x5D448, whole die. [ZS] Cpu.cs `CoreFuse = 0x5D448, CoreFuseShift = 11`.
const FUSE_CEZANNE: CoreFuse = CoreFuse {
    addr: 0x0005_D448,
    shift: 11,
    die_wide: true,
};

/// Curve Optimizer commands of one die.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSet {
    pub codename: Codename,
    /// Hardware-accepted offsets (not "safe" ones).
    pub co_range: RangeInclusive<CoOffset>,
    /// Mailbox of the set commands.
    pub mailbox: MailboxKind,
    /// Mailbox of the read (APUs set via MP1 but read via RSMU).
    pub get_mailbox: MailboxKind,
    /// The read takes the bare physical slot, not the packed CCD/slot word.
    pub get_by_slot: bool,
    /// Verified classic layout (one 8-slot CCX per CCD): gates the core-slot map discovery.
    pub uniform_8core_ccds: bool,
    pub core_fuse: Option<CoreFuse>,
    /// SetDldoPsmMargin (per core).
    pub set_co: u32,
    /// SetAllDldoPsmMargin.
    pub set_all_co: u32,
    /// GetDldoPsmMargin.
    pub get_co: u32,
}

/// Zen 4 desktop CO commands on RSMU: [ZS] Zen4Settings.cs `Rsmu.SMU_MSG_SetDldoPsmMargin = 0x6`,
/// `SetAllDldoPsmMargin = 0x7`, `GetDldoPsmMargin = 0xD5`.
fn raphael_class(
    codename: Codename,
    co_range: RangeInclusive<CoOffset>,
    fuse: Option<CoreFuse>,
) -> CommandSet {
    CommandSet {
        codename,
        co_range,
        mailbox: MailboxKind::Rsmu,
        get_mailbox: MailboxKind::Rsmu,
        get_by_slot: false,
        uniform_8core_ccds: true,
        core_fuse: fuse,
        set_co: 0x06,
        set_all_co: 0x07,
        get_co: 0xD5,
    }
}

/// Vermeer-class CO on MP1: [ZS] Zen3Settings.cs `Mp1Smu.SMU_MSG_SetDldoPsmMargin = 0x35`,
/// `SetAllDldoPsmMargin = 0x36`; the read is MP1 0x48 per [UP].
fn vermeer_class(codename: Codename) -> CommandSet {
    CommandSet {
        codename,
        co_range: -30..=30,
        mailbox: MailboxKind::Mp1,
        get_mailbox: MailboxKind::Mp1,
        get_by_slot: false,
        uniform_8core_ccds: true,
        core_fuse: Some(FUSE_ZEN3_CLASS),
        set_co: 0x35,
        set_all_co: 0x36,
        get_co: 0x48,
    }
}

/// Phoenix-class APU CO: set on MP1 [ZS] APUSettings1_Phoenix.cs `Mp1Smu.SMU_MSG_SetDldoPsmMargin
/// = 0x4B`, `SetAllDldoPsmMargin = 0x4C`; read on RSMU with a per-die id.
fn phoenix_class(
    codename: Codename,
    co_range: RangeInclusive<CoOffset>,
    get_co: u32,
    uniform: bool,
) -> CommandSet {
    CommandSet {
        codename,
        co_range,
        mailbox: MailboxKind::Mp1,
        get_mailbox: MailboxKind::Rsmu,
        get_by_slot: false,
        uniform_8core_ccds: uniform,
        core_fuse: None,
        set_co: 0x4B,
        set_all_co: 0x4C,
        get_co,
    }
}

/// CO command set of `codename`; `None` for Zen 2 (no Curve Optimizer).
///
/// CO ranges [UP]: Zen 3 -30..=30, Zen 4 -50..=30, Zen 5 -50..=10 (firmware clamps at -50).
pub fn command_set(codename: Codename) -> Option<CommandSet> {
    let set = match codename {
        Codename::Zen2Matisse | Codename::Zen2CastlePeak => return None,
        Codename::Zen3Vermeer | Codename::Zen3Chagall | Codename::Zen3dWarhol => {
            vermeer_class(codename)
        }
        // [ZS] APUSettings1.cs Mp1 SetDldoPsmMargin 0x54 / SetAll 0x55; APUSettings1_Cezanne.cs
        // Rsmu GetDldoPsmMargin 0xC3 (taking the bare slot, [UP]).
        Codename::Zen3Cezanne => CommandSet {
            codename,
            co_range: -30..=30,
            mailbox: MailboxKind::Mp1,
            get_mailbox: MailboxKind::Rsmu,
            get_by_slot: true,
            uniform_8core_ccds: true,
            core_fuse: Some(FUSE_CEZANNE),
            set_co: 0x54,
            set_all_co: 0x55,
            get_co: 0xC3,
        },
        // [ZS] APUSettings1_Rembrandt.cs Rsmu GetDldoPsmMargin 0x2F.
        Codename::Zen3Rembrandt => phoenix_class(codename, -30..=30, 0x2F, true),
        Codename::Zen4Raphael => raphael_class(codename, -50..=30, Some(FUSE_RAPHAEL)),
        // [UP] uses the Zen 3-class fuse address for Storm Peak.
        Codename::Zen4StormPeak => raphael_class(codename, -50..=30, Some(FUSE_ZEN3_CLASS)),
        // [ZS] APUSettings1_Phoenix.cs Rsmu GetDldoPsmMargin 0xE1.
        Codename::Zen4Phoenix => phoenix_class(codename, -50..=30, 0xE1, true),
        // Heterogeneous 2+4c CCX: Phoenix commands, no slot map [UP].
        Codename::Zen4Phoenix2 => phoenix_class(codename, -50..=30, 0xE1, false),
        Codename::Zen5GraniteRidge => raphael_class(codename, -50..=10, Some(FUSE_GRANITE_RIDGE)),
        // [ZS] APUSettings1_Strix.cs Rsmu GetDldoPsmMargin 0xAF; Strix Halo shares it.
        Codename::Zen5StrixPoint | Codename::Zen5StrixHalo => {
            phoenix_class(codename, -50..=10, 0xAF, false)
        }
        // [ZS] Zen5Settings_ShimadaPeak.cs: Set 0x6, SetAll 0x7, Get 0xA3 (not 0xD5); no
        // verified fuse address (ZenStates marks it uncertain).
        Codename::Zen5ShimadaPeak => CommandSet {
            get_co: 0xA3,
            ..raphael_class(codename, -50..=10, None)
        },
    };
    Some(set)
}

/// Packs a per-core CO argument: `[31:28]` CCD, `[27:24]` CCX (0 from Zen 3 on: one CCX per
/// CCD), `[23:20]` physical slot in the CCD, `[15:0]` the offset as 16-bit two's complement.
/// [ZS] Cpu.cs `MakeCoreMask` (`ccd << 28 | (core % 8) << 20` for family > 0x17).
/// No range check: the writer checks the generation's range first.
pub fn encode_co_arg(ccd: u8, slot: u8, value: CoOffset) -> u32 {
    #[allow(clippy::cast_sign_loss)]
    let margin = (value as u32) & 0xFFFF;
    (u32::from(ccd & 0xF) << 28) | (u32::from(slot & 0xF) << 20) | margin
}

/// The offset in the low 16 bits of a CO read response (two's complement).
pub fn decode_co_arg(word: u32) -> CoOffset {
    #[allow(clippy::cast_possible_truncation)]
    let raw = (word & 0xFFFF) as u16;
    CoOffset::from(raw.cast_signed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_generation_tables() {
        let raphael = command_set(Codename::Zen4Raphael);
        assert_eq!(
            raphael.as_ref().map(|c| (
                c.set_co,
                c.set_all_co,
                c.get_co,
                c.mailbox,
                c.co_range.clone()
            )),
            Some((0x06, 0x07, 0xD5, MailboxKind::Rsmu, -50..=30))
        );
        let gr = command_set(Codename::Zen5GraniteRidge);
        assert_eq!(
            gr.as_ref().map(|c| (c.get_co, c.co_range.clone())),
            Some((0xD5, -50..=10))
        );
        assert_eq!(
            gr.and_then(|c| c.core_fuse).map(|f| f.addr),
            Some(0x304A_03DC)
        );
        let vermeer = command_set(Codename::Zen3Vermeer);
        assert_eq!(
            vermeer.as_ref().map(|c| (
                c.set_co,
                c.get_co,
                c.mailbox,
                c.get_mailbox,
                c.co_range.clone()
            )),
            Some((0x35, 0x48, MailboxKind::Mp1, MailboxKind::Mp1, -30..=30))
        );
        let cezanne = command_set(Codename::Zen3Cezanne);
        assert_eq!(
            cezanne
                .as_ref()
                .map(|c| (c.mailbox, c.get_mailbox, c.get_by_slot, c.get_co)),
            Some((MailboxKind::Mp1, MailboxKind::Rsmu, true, 0xC3))
        );
        assert_eq!(
            command_set(Codename::Zen5ShimadaPeak).map(|c| c.get_co),
            Some(0xA3)
        );
        assert_eq!(command_set(Codename::Zen2Matisse), None);
    }

    #[test]
    fn every_co_die_has_its_mailboxes() {
        let all = [
            Codename::Zen3Vermeer,
            Codename::Zen3Chagall,
            Codename::Zen3Cezanne,
            Codename::Zen3Rembrandt,
            Codename::Zen3dWarhol,
            Codename::Zen4Raphael,
            Codename::Zen4Phoenix,
            Codename::Zen4Phoenix2,
            Codename::Zen4StormPeak,
            Codename::Zen5GraniteRidge,
            Codename::Zen5StrixPoint,
            Codename::Zen5StrixHalo,
            Codename::Zen5ShimadaPeak,
        ];
        for c in all {
            let Some(set) = command_set(c) else {
                panic!("{c} lacks a command set")
            };
            assert!(mailbox_addrs(c, set.mailbox).is_some(), "{c} set mailbox");
            assert!(
                mailbox_addrs(c, set.get_mailbox).is_some(),
                "{c} get mailbox"
            );
            assert!(c.generation().is_some(), "{c}");
        }
        assert_eq!(
            mailbox_addrs(Codename::Zen4Raphael, MailboxKind::Rsmu),
            Some(MailboxAddrs {
                cmd: 0x03B1_0524,
                rsp: 0x03B1_0570,
                args: 0x03B1_0A40
            })
        );
    }

    #[test]
    fn co_argument_layout_and_round_trip() {
        assert_eq!(encode_co_arg(1, 5, -20), 0x1050_FFEC);
        assert_eq!(encode_co_arg(0, 7, 15), 0x0070_000F);
        for v in i16::MIN..=i16::MAX {
            let v = CoOffset::from(v);
            assert_eq!(decode_co_arg(encode_co_arg(1, 3, v)), v);
        }
        // A sign-extended 32-bit answer decodes the same.
        assert_eq!(decode_co_arg(0xFFFF_FFE2), -30);
    }
}
