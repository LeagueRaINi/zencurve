//! Curve Shaper writes over RSMU 0xA6 (SetCurveShaperMargin), Raphael only.
//!
//! Disassembly of the 7700X's SMU firmware 4.84.4.0 ([`ANALYSED_SMU_FIRMWARE`]), handler
//! 0x28DB0: arg0 = `(u8)High << 24 | (u8)Med << 16 | (u8)Low << 8 | tier`; tier (bits 6:0)
//! 0..=4 = Min, Low, Med, High, Max frequency (bit 7 ignored, tier > 4 -> status 0xFF); the
//! bands Low, Med, High are temperature; every cell is an i8 in Curve Optimizer steps. It
//! stores the tier into the PPTable copy in SMU RAM (+0x4CF + tier * 3, where the BIOS puts
//! its own Curve Shaper settings at boot), clamps every cell to [-50, +30] and pushes all
//! five tiers to the cores (per-core command 0x47). Nothing reads the cells back (RSMU 0x84,
//! ZenStates' "GetCurveShaperMargin", is a per-core broadcast and never sent); a reset
//! rebuilds them from the BIOS settings. Whether Zen 4 cores act on them is unknown: the
//! daemon measures it. [ZS] Zen4Settings.cs names the id and packs the same word (plus a
//! bit 7 that the firmware ignores).

use std::ops::RangeInclusive;

use zc_core::HwError;
use zc_hw::{Codename, SmnAccess};

use super::{SmuCo, SmuVersion, args1};
use crate::commands::{ANALYSED_SMU_FIRMWARE, MailboxAddrs, MailboxKind, mailbox_addrs};
use crate::mailbox::{SMU_ARGS, send};
use crate::pbo::{OC_CAP_CURVE_SHAPER, PboQuery, confirmed_read_only, pbo_command};

/// RSMU SetCurveShaperMargin ([ZS] Zen4Settings.cs; handler 0x28DB0 on 4.84.4.0).
const SET_CURVE_SHAPER_MARGIN: u32 = 0xA6;

/// What the firmware clamps every cell to (apply routine 0x28D58), in Curve Optimizer steps.
/// zencurve clamps first, so what it sends is what the SMU keeps.
pub const CURVE_SHAPER_RANGE: RangeInclusive<i8> = -50..=30;

/// A Curve Shaper frequency tier (the firmware's tier index 0..=4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CurveShaperTier {
    MinFreq,
    LowFreq,
    MedFreq,
    HighFreq,
    MaxFreq,
}

impl CurveShaperTier {
    pub const ALL: [CurveShaperTier; 5] = [
        CurveShaperTier::MinFreq,
        CurveShaperTier::LowFreq,
        CurveShaperTier::MedFreq,
        CurveShaperTier::HighFreq,
        CurveShaperTier::MaxFreq,
    ];

    fn index(self) -> u32 {
        match self {
            CurveShaperTier::MinFreq => 0,
            CurveShaperTier::LowFreq => 1,
            CurveShaperTier::MedFreq => 2,
            CurveShaperTier::HighFreq => 3,
            CurveShaperTier::MaxFreq => 4,
        }
    }
}

/// arg0 of 0xA6; `bands` = Low, Med, High temperature, sent as two's-complement bytes.
fn pack(tier: CurveShaperTier, [low, med, high]: [i8; 3]) -> u32 {
    let byte = |b: i8| u32::from(b.cast_unsigned());
    byte(high) << 24 | byte(med) << 16 | byte(low) << 8 | tier.index()
}

impl<S: SmnAccess> SmuCo<S> {
    /// Whether Curve Shaper may be written here: a Raphael CPU, SMU firmware on
    /// [`ANALYSED_SMU_FIRMWARE`], and the CPU's Curve Shaper capability (RSMU 0x6F bit 2).
    /// Sends only those two confirmed getters (MP1 0x02, RSMU 0x6F), and nothing at all on
    /// another die. `Err(HwError::Unsupported(reason))`, `reason` an owner sentence, when it
    /// may not; any other error when the SMU did not answer. Decided once; a query that got
    /// no answer is asked again next time.
    pub fn curve_shaper_support(&self) -> Result<(), HwError> {
        self.curve_shaper_mailbox().map(|_| ())
    }

    /// Writes one tier: `bands` = Low, Med, High temperature, in Curve Optimizer steps, each
    /// clamped to [`CURVE_SHAPER_RANGE`] first. Returns the values sent. The SMU keeps them
    /// until the next reset; nothing reads them back. Sends nothing unless
    /// [`Self::curve_shaper_support`] passes.
    pub fn set_curve_shaper_tier(
        &self,
        tier: CurveShaperTier,
        bands: [i8; 3],
    ) -> Result<[i8; 3], HwError> {
        let rsmu = self.curve_shaper_mailbox()?;
        let (lo, hi) = (*CURVE_SHAPER_RANGE.start(), *CURVE_SHAPER_RANGE.end());
        let sent = bands.map(|b| b.clamp(lo, hi));
        if sent != bands {
            tracing::warn!(?tier, ?bands, ?sent, "Curve Shaper values clamped");
        }
        self.send_curve_shaper_tier(rsmu, tier, sent)?;
        tracing::info!(
            ?tier,
            low = sent[0],
            med = sent[1],
            high = sent[2],
            "Curve Shaper tier set"
        );
        Ok(sent)
    }

    /// All five tiers (15 cells) to 0. Sends nothing unless [`Self::curve_shaper_support`]
    /// passes.
    pub fn zero_curve_shaper(&self) -> Result<(), HwError> {
        let rsmu = self.curve_shaper_mailbox()?;
        for tier in CurveShaperTier::ALL {
            self.send_curve_shaper_tier(rsmu, tier, [0; 3])?;
        }
        Ok(())
    }

    fn send_curve_shaper_tier(
        &self,
        rsmu: MailboxAddrs,
        tier: CurveShaperTier,
        bands: [i8; 3],
    ) -> Result<(), HwError> {
        send(
            &self.smn,
            rsmu,
            SET_CURVE_SHAPER_MARGIN,
            args1(pack(tier, bands)),
            self.attempts,
        )
        .map(|_| ())
    }

    fn curve_shaper_mailbox(&self) -> Result<MailboxAddrs, HwError> {
        let decided = match self.shaper.get() {
            Some(decided) => decided,
            None => {
                let decided = self.decide_curve_shaper()?;
                self.shaper.get_or_init(|| decided)
            }
        };
        decided.clone().map_err(HwError::Unsupported)
    }

    /// `Ok(Err(reason))`: definitely not here. `Err`: the SMU did not answer (not kept).
    fn decide_curve_shaper(&self) -> Result<Result<MailboxAddrs, String>, HwError> {
        let codename = self.cmds.codename;
        if codename != Codename::Zen4Raphael {
            return Ok(Err(
                "zencurve writes Curve Shaper only on Ryzen 7000 (Raphael) CPUs: \
                 this CPU's SMU has not been analysed for it."
                    .into(),
            ));
        }
        let query = PboQuery::OcCapabilities;
        let cmd = pbo_command(codename, query).filter(|_| confirmed_read_only(codename, query));
        let (Some(rsmu), Some(cmd)) = (mailbox_addrs(codename, MailboxKind::Rsmu), cmd) else {
            return Ok(Err(format!(
                "{codename} has no confirmed Curve Shaper capability query."
            )));
        };
        let version = self.smu_version()?;
        if !ANALYSED_SMU_FIRMWARE.contains(&(codename, version.0)) {
            let analysed: Vec<String> = ANALYSED_SMU_FIRMWARE
                .iter()
                .filter(|(c, _)| *c == codename)
                .map(|&(_, v)| SmuVersion(v).to_string())
                .collect();
            return Ok(Err(format!(
                "This CPU's SMU firmware {version} has not been analysed for Curve Shaper \
                 (analysed: {}).",
                analysed.join(", ")
            )));
        }
        let mask = send(&self.smn, rsmu, cmd, [0; SMU_ARGS], self.attempts)?[0];
        if mask & OC_CAP_CURVE_SHAPER == 0 {
            return Ok(Err(format!(
                "This CPU does not offer Curve Shaper: its overclocking capability mask \
                 {mask:#x} has bit 2 clear."
            )));
        }
        Ok(Ok(rsmu))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulator::{Fault, SmuEmulator};
    use crate::testutil::hw_topology;

    /// What RSMU 0x6F answered on the owner's 7700X (bit 2 set).
    const OWNER_MASK: u32 = 0x1E7;

    fn smu(codename: Codename, mask: u32) -> Result<SmuCo<SmuEmulator>, HwError> {
        let emu = SmuEmulator::new(codename)?;
        emu.answer_query(MailboxKind::Rsmu, 0x6F, [mask, 0, 0, 0, 0, 0]);
        emu.answer_query(MailboxKind::Rsmu, SET_CURVE_SHAPER_MARGIN, [0; SMU_ARGS]);
        let cores: Vec<(u32, u8)> = (0..8).map(|c| (c, 0)).collect();
        Ok(SmuCo::new(emu, &hw_topology(codename, &cores, true))?.with_poll_attempts(32))
    }

    /// arg0 of every 0xA6 sent, all on RSMU.
    fn shaper_words(co: &SmuCo<SmuEmulator>) -> Vec<u32> {
        let sent = co.smn.sent();
        let shaper: Vec<_> = sent
            .iter()
            .filter(|c| c.cmd == SET_CURVE_SHAPER_MARGIN)
            .collect();
        assert!(shaper.iter().all(|c| c.mailbox == MailboxKind::Rsmu));
        shaper.iter().map(|c| c.args[0]).collect()
    }

    #[test]
    fn packs_tiers_and_clamps_to_the_firmware_range() -> Result<(), HwError> {
        let co = smu(Codename::Zen4Raphael, OWNER_MASK)?;
        assert_eq!(
            co.set_curve_shaper_tier(CurveShaperTier::LowFreq, [-5, 0, 12])?,
            [-5, 0, 12]
        );
        assert_eq!(
            co.set_curve_shaper_tier(CurveShaperTier::MaxFreq, [-80, 31, i8::MIN])?,
            [-50, 30, -50]
        );
        co.zero_curve_shaper()?;
        assert_eq!(
            shaper_words(&co),
            vec![0x0C00_FB01, 0xCE1E_CE04, 0, 1, 2, 3, 4]
        );
        Ok(())
    }

    #[test]
    fn writes_only_where_analysed_and_offered() -> Result<(), HwError> {
        let refused = |co: &SmuCo<SmuEmulator>| {
            matches!(co.zero_curve_shaper(), Err(HwError::Unsupported(_)))
                && matches!(
                    co.set_curve_shaper_tier(CurveShaperTier::MinFreq, [10; 3]),
                    Err(HwError::Unsupported(_))
                )
                && shaper_words(co).is_empty()
        };
        // Another die: not even the getters are sent.
        let co = smu(Codename::Zen5GraniteRidge, OWNER_MASK)?;
        assert!(refused(&co));
        assert!(co.smn.sent().is_empty());
        // Raphael on SMU firmware nobody analysed.
        let co = smu(Codename::Zen4Raphael, OWNER_MASK)?;
        co.smn.set_version(0x0454_0500);
        assert!(refused(&co));
        // Raphael without the capability bit.
        let co = smu(Codename::Zen4Raphael, OWNER_MASK & !OC_CAP_CURVE_SHAPER)?;
        assert!(refused(&co));
        Ok(())
    }

    /// A failed query is not "unsupported": it is asked again.
    #[test]
    fn an_smn_failure_is_not_remembered_as_unsupported() -> Result<(), HwError> {
        let co = smu(Codename::Zen4Raphael, OWNER_MASK)?;
        co.smn.inject(Fault::SmnIo);
        let first = co.curve_shaper_support();
        assert!(
            first
                .as_ref()
                .is_err_and(|e| !matches!(e, HwError::Unsupported(_))),
            "{first:?}"
        );
        co.smn.clear_fault();
        co.curve_shaper_support()?;
        Ok(())
    }
}
