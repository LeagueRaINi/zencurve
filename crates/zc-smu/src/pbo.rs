//! Read-only PBO and firmware state: PBO scalar, boost limit, overclocking capabilities,
//! fused PBO limits, EXPO and LN2 mode, as the SMU reports them.
//!
//! **Only messages whose firmware handler is confirmed to be a pure getter are sent**
//! ([`confirmed_read_only`]): it only reads SMU RAM, answers in the argument registers and
//! makes no RAM store and no per-core broadcast. A ZenStates-Core name is not enough: on the
//! 7700X's SMU firmware (Raphael, 4.84.4.0) its "GetCurveShaperMargin" (RSMU 0x84) answers
//! nothing and broadcasts a per-core command of unknown effect, and Curve Shaper margins
//! have no getter at all (write-only from the OS), so zencurve has no Curve Shaper query.
//! Ids not confirmed on a die are listed (from ZenStates-Core) but not sent.
//!
//! Confirmations come from a disassembly of the RSMU dispatch table (at 0x6fdc, 0xDF
//! entries) of the SMU firmware in the owner's BIOS 3854 (ASUS PRIME B650M-K): PSP entry
//! SMU_OFFCHIP_FW, header version 0x04540400 (= the 4.84.4.0 that GetSmuVersion reports).
//!
//! A sent query is one message on the RSMU mailbox with six zero arguments, through
//! [`crate::mailbox::send`] (its lock, busy and wedge handling); the protocol itself writes
//! only the argument and command registers. A status other than OK is "not supported here"
//! and the next query is still sent; one that gets no answer (or an SMN failure, or a wedged
//! mailbox) stops the rest.
//!
//! Message ids are facts from ZenStates-Core [ZS], rev aeeabc00b48456e0bf4013667a542c2352ffec58,
//! `Hardware/Smu/Settings/*.cs` (all `Rsmu.SMU_MSG_*`, so all on RSMU), by the settings class
//! [ZS] `Hardware/SMU.cs` `GetMaintainedSettings` gives each die
//! (<https://github.com/irusanov/ZenStates-Core/tree/aeeabc00b48456e0bf4013667a542c2352ffec58>):
//! - Vermeer, Chagall (and the 5800X3D, model 0x21 = Vermeer there): `Zen3Settings`, which
//!   inherits its RSMU messages from `Zen2Settings`;
//! - Raphael, Dragon Range, Storm Peak: `Zen4Settings`; Granite Ridge: `Zen5Settings`, which
//!   inherits `Zen4Settings`;
//! - Shimada Peak: `Zen5Settings_ShimadaPeak`;
//! - Cezanne: `APUSettings1_Cezanne` (inherits `APUSettings1`);
//! - Rembrandt, Phoenix, Hawk Point, Phoenix2, Strix Point, Krackan, Strix Halo:
//!   `APUSettings1_Rembrandt`/`_Strix`, which inherit `APUSettings1_Phoenix` and `APUSettings1`.
//!
//! Decoding follows [ZS] `Hardware/Smu/Commands/*.cs` and `Cpu.cs`.

use std::fmt;

use zc_core::HwError;
use zc_hw::{Codename, SmnAccess};

use crate::commands::{MailboxKind, mailbox_addrs};
use crate::mailbox::{SMU_ARGS, is_mailbox_wedged, send};
use zc_core::smu_status::status_name;

/// One read-only query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PboQuery {
    /// `GetPBOScalar`.
    PboScalar,
    /// `GetBoostLimitFrequency` (Fmax).
    BoostLimit,
    /// `IsOverclockable` (capability bits).
    OcCapabilities,
    /// `GetPboFusedPowerLimit`.
    FusedPowerLimit,
    /// `GetPboFusedSlowLimit`.
    FusedSlowLimit,
    /// `GetPboFusedFastLimit`.
    FusedFastLimit,
    /// `GetPboFusedApuSlowLimit`.
    FusedApuSlowLimit,
    /// `GetPboFusedVrmVddTdcCurrent`.
    FusedVddTdcCurrent,
    /// `GetPboFusedVrmSocTdcCurrent`.
    FusedSocTdcCurrent,
    /// `GetEXPOProfileActive`.
    ExpoProfileActive,
    /// `GetLN2Mode`.
    Ln2Mode,
}

impl PboQuery {
    pub const ALL: [PboQuery; 11] = [
        PboQuery::OcCapabilities,
        PboQuery::PboScalar,
        PboQuery::BoostLimit,
        PboQuery::FusedPowerLimit,
        PboQuery::FusedSlowLimit,
        PboQuery::FusedFastLimit,
        PboQuery::FusedApuSlowLimit,
        PboQuery::FusedVddTdcCurrent,
        PboQuery::FusedSocTdcCurrent,
        PboQuery::ExpoProfileActive,
        PboQuery::Ln2Mode,
    ];

    /// The message name in [ZS].
    pub fn smu_name(self) -> &'static str {
        match self {
            PboQuery::PboScalar => "GetPBOScalar",
            PboQuery::BoostLimit => "GetBoostLimitFrequency",
            PboQuery::OcCapabilities => "IsOverclockable",
            PboQuery::FusedPowerLimit => "GetPboFusedPowerLimit",
            PboQuery::FusedSlowLimit => "GetPboFusedSlowLimit",
            PboQuery::FusedFastLimit => "GetPboFusedFastLimit",
            PboQuery::FusedApuSlowLimit => "GetPboFusedApuSlowLimit",
            PboQuery::FusedVddTdcCurrent => "GetPboFusedVrmVddTdcCurrent",
            PboQuery::FusedSocTdcCurrent => "GetPboFusedVrmSocTdcCurrent",
            PboQuery::ExpoProfileActive => "GetEXPOProfileActive",
            PboQuery::Ln2Mode => "GetLN2Mode",
        }
    }
}

/// Whether the firmware analysis (module doc) showed `query`'s handler on `codename` to be a
/// pure getter. Only these are sent. Raphael, SMU firmware 4.84.4.0 (handler addresses):
/// - 0x6F IsOverclockable (same handler as MP1 0x2C): word 0 = OC capability mask;
/// - 0x6D GetPBOScalar (0x252b4): word 0 = 0 when a flag byte is set, else a stored dword;
/// - 0x6E GetBoostLimitFrequency (0x28aac): word 0 = round(stored float × 1000);
/// - 0xD9, 0xDA, 0xDB, 0xDC fused limits (0x24aa4, 0x24ae0, 0x24cf4, 0x2578c): status 0xFF
///   without data unless the fused table is valid, else word 0 = trunc(float × 1000) of
///   fused-table offsets 4, 8, 0x18, 0x1C;
/// - 0xDD GetLN2Mode (0x1d490): word 0 = a stored byte;
/// - 0x35 GetEXPOProfileActive (0x23028): word 0 = an opaque bitfield (four nibbles at bits
///   0-15, flags at bits 24-29), not obviously "EXPO active".
pub fn confirmed_read_only(codename: Codename, query: PboQuery) -> bool {
    match codename {
        Codename::Zen4Raphael => match query {
            PboQuery::OcCapabilities
            | PboQuery::PboScalar
            | PboQuery::BoostLimit
            | PboQuery::FusedPowerLimit
            | PboQuery::FusedApuSlowLimit
            | PboQuery::FusedVddTdcCurrent
            | PboQuery::FusedSocTdcCurrent
            | PboQuery::ExpoProfileActive
            | PboQuery::Ln2Mode => true,
            // No Raphael message for these at all.
            PboQuery::FusedSlowLimit | PboQuery::FusedFastLimit => false,
        },
        // Not analysed.
        Codename::Zen2Matisse
        | Codename::Zen2CastlePeak
        | Codename::Zen3Vermeer
        | Codename::Zen3Chagall
        | Codename::Zen3Cezanne
        | Codename::Zen3Rembrandt
        | Codename::Zen3dWarhol
        | Codename::Zen4Phoenix
        | Codename::Zen4Phoenix2
        | Codename::Zen4StormPeak
        | Codename::Zen5GraniteRidge
        | Codename::Zen5StrixPoint
        | Codename::Zen5StrixHalo
        | Codename::Zen5ShimadaPeak => false,
    }
}

/// The [ZS] settings class whose RSMU messages a die uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Zen2,
    Zen4,
    ShimadaPeak,
    Apu1,
    Apu1Phoenix,
}

fn class(codename: Codename) -> Option<Class> {
    match codename {
        // No Curve Optimizer: zc-smu never drives these.
        Codename::Zen2Matisse | Codename::Zen2CastlePeak => None,
        Codename::Zen3Vermeer | Codename::Zen3Chagall | Codename::Zen3dWarhol => Some(Class::Zen2),
        Codename::Zen4Raphael | Codename::Zen4StormPeak | Codename::Zen5GraniteRidge => {
            Some(Class::Zen4)
        }
        Codename::Zen5ShimadaPeak => Some(Class::ShimadaPeak),
        Codename::Zen3Cezanne => Some(Class::Apu1),
        Codename::Zen3Rembrandt
        | Codename::Zen4Phoenix
        | Codename::Zen4Phoenix2
        | Codename::Zen5StrixPoint
        | Codename::Zen5StrixHalo => Some(Class::Apu1Phoenix),
    }
}

/// The RSMU message id [ZS] gives `query` on `codename`, if any. Not necessarily sent: see
/// [`confirmed_read_only`].
pub fn pbo_command(codename: Codename, query: PboQuery) -> Option<u32> {
    use PboQuery as Q;
    match class(codename)? {
        // [ZS] Zen2Settings.cs: GetPBOScalar 0x6C, IsOverclockable 0x6F,
        // GetBoostLimitFrequency 0x6E.
        Class::Zen2 => match query {
            Q::PboScalar => Some(0x6C),
            Q::BoostLimit => Some(0x6E),
            Q::OcCapabilities => Some(0x6F),
            Q::FusedPowerLimit
            | Q::FusedSlowLimit
            | Q::FusedFastLimit
            | Q::FusedApuSlowLimit
            | Q::FusedVddTdcCurrent
            | Q::FusedSocTdcCurrent
            | Q::ExpoProfileActive
            | Q::Ln2Mode => None,
        },
        // [ZS] Zen4Settings.cs: GetPBOScalar 0x6D, GetBoostLimitFrequency 0x6E,
        // IsOverclockable 0x6F, GetPboFusedPowerLimit 0xDC, GetPboFusedApuSlowLimit 0xDA,
        // GetPboFusedVrmVddTdcCurrent 0xDB, GetPboFusedVrmSocTdcCurrent 0xD9,
        // GetEXPOProfileActive 0x35, GetLN2Mode 0xDD. (Its GetCurveShaperMargin 0x84 is left
        // out: not a getter, see the module doc.)
        Class::Zen4 => match query {
            Q::PboScalar => Some(0x6D),
            Q::BoostLimit => Some(0x6E),
            Q::OcCapabilities => Some(0x6F),
            Q::FusedPowerLimit => Some(0xDC),
            Q::FusedApuSlowLimit => Some(0xDA),
            Q::FusedVddTdcCurrent => Some(0xDB),
            Q::FusedSocTdcCurrent => Some(0xD9),
            Q::ExpoProfileActive => Some(0x35),
            Q::Ln2Mode => Some(0xDD),
            Q::FusedSlowLimit | Q::FusedFastLimit => None,
        },
        // [ZS] Zen5Settings_ShimadaPeak.cs: GetPBOScalar 0x6D, IsOverclockable 0x6F,
        // GetLN2Mode 0xA6.
        Class::ShimadaPeak => match query {
            Q::PboScalar => Some(0x6D),
            Q::OcCapabilities => Some(0x6F),
            Q::Ln2Mode => Some(0xA6),
            Q::BoostLimit
            | Q::FusedPowerLimit
            | Q::FusedSlowLimit
            | Q::FusedFastLimit
            | Q::FusedApuSlowLimit
            | Q::FusedVddTdcCurrent
            | Q::FusedSocTdcCurrent
            | Q::ExpoProfileActive => None,
        },
        // [ZS] APUSettings1.cs: GetPBOScalar 0xF, GetBoostLimitFrequency 0x42,
        // IsOverclockable 0x82, GetPboFusedPowerLimit 0x11, GetPboFusedSlowLimit 0x12,
        // GetPboFusedFastLimit 0x13, GetPboFusedApuSlowLimit 0x14,
        // GetPboFusedVrmVddTdcCurrent 0x15, GetPboFusedVrmSocTdcCurrent 0x16 (the same ids
        // again in APUSettings1_Phoenix.cs); APUSettings1_Phoenix.cs adds
        // GetEXPOProfileActive 0xDB and GetLN2Mode 0xC4.
        c @ (Class::Apu1 | Class::Apu1Phoenix) => match query {
            Q::PboScalar => Some(0x0F),
            Q::BoostLimit => Some(0x42),
            Q::OcCapabilities => Some(0x82),
            Q::FusedPowerLimit => Some(0x11),
            Q::FusedSlowLimit => Some(0x12),
            Q::FusedFastLimit => Some(0x13),
            Q::FusedApuSlowLimit => Some(0x14),
            Q::FusedVddTdcCurrent => Some(0x15),
            Q::FusedSocTdcCurrent => Some(0x16),
            Q::ExpoProfileActive => (c == Class::Apu1Phoenix).then_some(0xDB),
            Q::Ln2Mode => (c == Class::Apu1Phoenix).then_some(0xC4),
        },
    }
}

/// `IsOverclockable` bit 2. Raphael firmware analysis (handler 0x1D1A4, fuse/feature id
/// 0x2CDA): the Curve Shaper capability; AMD's own overclocking menu offers Curve Shaper only
/// when it is set.
pub const OC_CAP_CURVE_SHAPER: u32 = 0x4;

/// Capability bits of `IsOverclockable` word 0 ([ZS] Cpu.cs `OcCapabilities`).
const OC_CAPABILITIES: [(u32, &str); 6] = [
    (0x1, "overclocking enabled"),
    (0x2, "power limits available"),
    (
        OC_CAP_CURVE_SHAPER,
        "bit 2 (PBO available per ZenStates; Curve Shaper capability per the Raphael firmware)",
    ),
    (0x10, "GPU overclocking available"),
    (0x20, "EXPO profiles available"),
    (0x2_0000, "GPU overclocking enabled"),
];

/// What word 0 of a query's answer means, as far as known. Every reading also shows the
/// raw words.
#[derive(Debug, Clone, PartialEq)]
pub enum PboValue {
    /// IEEE 754 single, as [ZS] GetPBOScalar.cs reads it; the firmware stores a dword whose
    /// format is unconfirmed (0 when a flag is set).
    Scalar(f32),
    /// round(GHz float × 1000) in the firmware: probably MHz ([ZS] Cpu.cs `GetFMax`).
    Mhz(u32),
    /// Capability bits.
    OcCapabilities(u32),
    /// trunc(float × 1000) of a fused limit: probably mW or mA ([ZS] GetPboFusedLimits.cs
    /// names no unit; which limit each message returns is unverified).
    Fused(u32),
    /// An opaque bitfield (0x35; [ZS] reads bit 24 as "EXPO profile active").
    Bits(u32),
    /// A stored byte; [ZS] Cpu.cs `GetLN2Mode` reads 1 as LN2 mode on.
    Ln2(u32),
}

/// Decodes word 0 of the answer to `query`.
pub fn decode(query: PboQuery, words: &[u32; SMU_ARGS]) -> PboValue {
    let w0 = words[0];
    match query {
        PboQuery::PboScalar => PboValue::Scalar(f32::from_bits(w0)),
        PboQuery::BoostLimit => PboValue::Mhz(w0),
        PboQuery::OcCapabilities => PboValue::OcCapabilities(w0),
        PboQuery::FusedPowerLimit
        | PboQuery::FusedSlowLimit
        | PboQuery::FusedFastLimit
        | PboQuery::FusedApuSlowLimit
        | PboQuery::FusedVddTdcCurrent
        | PboQuery::FusedSocTdcCurrent => PboValue::Fused(w0),
        PboQuery::ExpoProfileActive => PboValue::Bits(w0),
        PboQuery::Ln2Mode => PboValue::Ln2(w0),
    }
}

impl fmt::Display for PboValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PboValue::Scalar(s) if s.is_finite() => {
                write!(f, "{s:.2} if read as a float (format unconfirmed)")
            }
            PboValue::Scalar(_) => f.write_str("not a float (format unconfirmed)"),
            PboValue::Mhz(m) => write!(f, "{m} (probably MHz)"),
            PboValue::OcCapabilities(raw) => {
                let names: Vec<&str> = OC_CAPABILITIES
                    .iter()
                    .filter(|(bit, _)| raw & bit != 0)
                    .map(|(_, name)| *name)
                    .collect();
                let known: u32 = OC_CAPABILITIES.iter().map(|(bit, _)| bit).sum();
                match (names.is_empty(), raw & !known) {
                    (true, 0) => f.write_str("none"),
                    (false, 0) => f.write_str(&names.join(", ")),
                    (true, rest) => write!(f, "unknown bits {rest:#x}"),
                    (false, rest) => write!(f, "{}, unknown bits {rest:#x}", names.join(", ")),
                }
            }
            PboValue::Fused(v) => write!(f, "{v} (probably mW or mA)"),
            PboValue::Bits(v) => write!(
                f,
                "opaque bitfield; bit 24 (\"EXPO active\" per ZenStates, unconfirmed) = {}",
                (v >> 24) & 1
            ),
            PboValue::Ln2(v) => write!(f, "LN2 mode {}", if *v == 1 { "on" } else { "off" }),
        }
    }
}

/// What came of one query.
#[derive(Debug, Clone, PartialEq)]
pub enum PboOutcome {
    Answered {
        words: [u32; SMU_ARGS],
        value: PboValue,
    },
    /// The SMU answered with this status instead of OK (unknown command, failed, rejected):
    /// not supported here.
    NotSupported { status: u32 },
    /// [ZS] names a message, but its handler is not confirmed read-only: not sent.
    Unconfirmed,
    /// [ZS] documents no message for this die: not sent.
    NotDocumented,
    /// No answer, an SMN failure or a wedged mailbox; the queries after it were not sent.
    Failed { error: String, wedged: bool },
    /// Not sent because an earlier query failed.
    Skipped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PboReading {
    pub query: PboQuery,
    /// RSMU message id, `None` when not documented for the die.
    pub cmd: Option<u32>,
    pub outcome: PboOutcome,
}

impl fmt::Display for PboReading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.query.smu_name())?;
        if let Some(cmd) = self.cmd {
            write!(f, " (RSMU {cmd:#04x})")?;
        }
        match &self.outcome {
            PboOutcome::Answered { words, value } => {
                let hex: Vec<String> = words.iter().map(|w| format!("{w:08x}")).collect();
                write!(f, ": {} -> {value}", hex.join(" "))
            }
            PboOutcome::NotSupported { status } => write!(
                f,
                ": not supported here (SMU status {status:#04x}: {})",
                status_name(*status)
            ),
            PboOutcome::Unconfirmed => {
                f.write_str(": not sent (not yet confirmed read-only on this firmware)")
            }
            PboOutcome::NotDocumented => f.write_str(": not documented for this CPU (not sent)"),
            PboOutcome::Failed { error, .. } => write!(f, ": failed ({error}); the rest not sent"),
            PboOutcome::Skipped => f.write_str(": not sent (an earlier query failed)"),
        }
    }
}

/// Sends those of `queries` that are confirmed read-only on `codename` to its RSMU mailbox,
/// in order, and reports every one. A refused query does not stop the others; one that
/// fails without an SMU answer does (see the module doc).
pub fn read_pbo(
    smn: &dyn SmnAccess,
    codename: Codename,
    queries: &[PboQuery],
    attempts: u32,
) -> Vec<PboReading> {
    read_pbo_with(smn, codename, queries, attempts, confirmed_read_only)
}

fn read_pbo_with(
    smn: &dyn SmnAccess,
    codename: Codename,
    queries: &[PboQuery],
    attempts: u32,
    confirmed: impl Fn(Codename, PboQuery) -> bool,
) -> Vec<PboReading> {
    let rsmu = mailbox_addrs(codename, MailboxKind::Rsmu);
    let mut failed = false;
    queries
        .iter()
        .map(|&query| {
            let cmd = pbo_command(codename, query).filter(|_| rsmu.is_some());
            let outcome = match (cmd, rsmu) {
                (Some(_), Some(_)) if !confirmed(codename, query) => PboOutcome::Unconfirmed,
                (Some(_), Some(_)) if failed => PboOutcome::Skipped,
                (Some(cmd), Some(addrs)) => match send(smn, addrs, cmd, [0; SMU_ARGS], attempts) {
                    Ok(words) => PboOutcome::Answered {
                        value: decode(query, &words),
                        words,
                    },
                    // A status the SMU itself wrote (8-bit, not OK).
                    Err(HwError::Smu { status, .. }) if (1..=0xFF).contains(&status) => {
                        PboOutcome::NotSupported { status }
                    }
                    Err(e) => {
                        failed = true;
                        PboOutcome::Failed {
                            wedged: is_mailbox_wedged(&e),
                            error: e.to_string(),
                        }
                    }
                },
                (None, _) | (_, None) => PboOutcome::NotDocumented,
            };
            PboReading {
                query,
                cmd,
                outcome,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulator::{Fault, SmuEmulator};
    use zc_core::smu_status::{STATUS_REJECTED_PREREQ, STATUS_UNKNOWN_CMD};

    /// A Raphael SMU that answers every [ZS] query id.
    fn raphael() -> Result<SmuEmulator, HwError> {
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?;
        for q in PboQuery::ALL {
            if let Some(cmd) = pbo_command(Codename::Zen4Raphael, q) {
                emu.answer_query(MailboxKind::Rsmu, cmd, [0x27, 0, 0, 0, 0, 0]);
            }
        }
        Ok(emu)
    }

    #[test]
    fn unconfirmed_messages_are_never_sent() -> Result<(), HwError> {
        // Granite Ridge has Raphael's ZenStates ids, but its firmware was not analysed.
        let emu = SmuEmulator::new(Codename::Zen5GraniteRidge)?;
        let r = read_pbo(&emu, Codename::Zen5GraniteRidge, &PboQuery::ALL, 16);
        assert!(emu.sent().is_empty());
        assert!(r.iter().all(|x| matches!(
            x.outcome,
            PboOutcome::Unconfirmed | PboOutcome::NotDocumented
        )));
        // Raphael: the confirmed getters, on RSMU, with zero arguments.
        let emu = raphael()?;
        let r = read_pbo(&emu, Codename::Zen4Raphael, &PboQuery::ALL, 16);
        let sent = emu.sent();
        assert_eq!(
            sent.len(),
            r.iter()
                .filter(|x| matches!(x.outcome, PboOutcome::Answered { .. }))
                .count()
        );
        assert!(
            sent.iter()
                .all(|c| c.mailbox == MailboxKind::Rsmu && c.args == [0; SMU_ARGS])
        );
        assert!(matches!(
            r[0].outcome,
            PboOutcome::Answered {
                value: PboValue::OcCapabilities(0x27),
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn a_refused_query_does_not_stop_the_rest_a_silent_one_does() -> Result<(), HwError> {
        let all = |_: Codename, _: PboQuery| true;
        let queries = [
            PboQuery::OcCapabilities,
            PboQuery::BoostLimit,
            PboQuery::Ln2Mode,
        ];
        // Refused (prerequisite not met, unknown command): each query on its own.
        let emu = raphael()?;
        emu.inject(Fault::Status(STATUS_REJECTED_PREREQ));
        let r = read_pbo_with(&emu, Codename::Zen4Raphael, &queries, 16, all);
        assert!(r.iter().all(|x| x.outcome
            == PboOutcome::NotSupported {
                status: STATUS_REJECTED_PREREQ
            }));
        assert_eq!(emu.sent().len(), 3);
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?;
        let r = read_pbo_with(&emu, Codename::Zen4Raphael, &queries, 16, all);
        assert!(r.iter().all(|x| x.outcome
            == PboOutcome::NotSupported {
                status: STATUS_UNKNOWN_CMD
            }));

        // No answer: nothing more is sent, and the next read finds the mailbox wedged.
        let emu = raphael()?;
        emu.inject(Fault::NoResponse);
        let r = read_pbo_with(&emu, Codename::Zen4Raphael, &queries, 16, all);
        assert!(matches!(
            r[0].outcome,
            PboOutcome::Failed { wedged: false, .. }
        ));
        assert!(r[1..].iter().all(|x| x.outcome == PboOutcome::Skipped));
        assert_eq!(emu.sent().len(), 1);
        let r = read_pbo_with(&emu, Codename::Zen4Raphael, &queries[..1], 16, all);
        assert!(matches!(
            r[0].outcome,
            PboOutcome::Failed { wedged: true, .. }
        ));
        assert_eq!(emu.sent().len(), 1);
        Ok(())
    }
}
