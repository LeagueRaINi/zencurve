// Ported from linux-corecycler src/corecycler/smu/driver.py (GPL-3.0-or-later).
//! Core-slot map: which physical SMU slot `(CCD, slot)` each BIOS core sits in.
//!
//! The SMU addresses cores by physical slot within a CCD, counting fused-off cores. The
//! kernel's core id is that physical numbering on most machines (a fused-off core leaves a
//! hole), but some BIOS/AGESA builds renumber core ids contiguously on harvested parts
//! (upstream issue #11, a 5600X), which hides the fused-off slots. Rules per CCD group
//! (upstream `RyzenSMU.set_topology`):
//! - a full 8-core group is identity under any numbering, no SMN traffic;
//! - a hole inside the group's own 8-slot window proves physical numbering (slot =
//!   `core_id % 8`), but only while every present CPU is online (an offlined core fakes a
//!   hole);
//! - anything else reads the CCD's core-disable fuse and maps the group's cores onto the
//!   live slots in ascending order. The CO read cannot stand in for the fuse: it answers on
//!   every in-range slot.
//! - an unreadable fuse, a fuse disagreeing with the OS, or no verified fuse address refuses
//!   per-core CO (fail closed beats tuning the wrong core).
//!
//! Only the generation's verified classic layout (`uniform_8core_ccds`) with every core in a
//! known L3 group of at most 8 cores is mapped; heterogeneous or dense dies (Phoenix2, Hawk
//! Point 2, Strix Point, Krackan, Strix Halo) and topologies without L3 information refuse
//! rather than guess an address (invariants I3, I7).
//!
//! The CCD in the CO word is the PHYSICAL CCD index (ZenStates-Core Cpu.cs `MakeCoreMask`
//! with `PhysicalCcd`), while the topology's `ccd` is the logical L3 rank. The two agree
//! only when the populated CCD sites are exactly 0..n-1, which is verified from k10temp's
//! `Tccd` sensors or the CCD enable fuses; anything else refuses.

use std::collections::{BTreeMap, BTreeSet};

use zc_core::{CoreId, HwError};
use zc_hw::{HwTopology, SmnAccess};

use crate::commands::{CCD_FUSE_SHIFT, CcdFuse, CommandSet};

/// Physical slots per CCD on every CO-capable classic layout (one 8-core CCX per CCD).
const SLOTS_PER_CCD: u32 = 8;

/// Where the SMU finds a core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotAddr {
    pub ccd: u8,
    pub slot: u8,
}

fn slot_of(os_core_id: u32) -> u8 {
    u8::try_from(os_core_id % SLOTS_PER_CCD).unwrap_or(0)
}

/// Builds the map for every core of `hw`. Reads fuses over `smn` only when the topology
/// does not prove itself.
pub fn build_core_map(
    cmds: &CommandSet,
    hw: &HwTopology,
    smn: &dyn SmnAccess,
) -> Result<BTreeMap<CoreId, SlotAddr>, HwError> {
    let name = cmds.codename;
    if !cmds.uniform_8core_ccds {
        return Err(HwError::Unsupported(format!(
            "the per-core Curve Optimizer address space of {name} (heterogeneous or dense core \
             complexes) is not verified: per-core CO stays disabled instead of guessing addresses"
        )));
    }
    if hw.cores.is_empty() || hw.cores.iter().any(|c| c.l3_id.is_none()) {
        return Err(HwError::Unsupported(
            "the kernel does not expose the L3 cache of every core, so the CCD of each core is \
             unknown: per-core CO stays disabled instead of guessing addresses"
                .into(),
        ));
    }

    // Group by CCD, core ids ascending within each group.
    let mut groups: BTreeMap<u8, Vec<(CoreId, u32)>> = BTreeMap::new();
    for (info, h) in hw.topology.cores.iter().zip(&hw.cores) {
        groups
            .entry(info.ccd)
            .or_default()
            .push((info.id, h.os_core_id));
    }
    for members in groups.values_mut() {
        members.sort_by_key(|(_, os)| *os);
    }
    if groups.values().any(|m| m.len() > SLOTS_PER_CCD as usize) {
        return Err(HwError::Unsupported(format!(
            "an L3 group of {name} holds more than 8 cores (dense core complex): per-core CO \
             stays disabled instead of guessing addresses"
        )));
    }
    verify_physical_ccds(cmds, hw, smn, groups.len())?;

    let offline_hint = if hw.all_online {
        ""
    } else {
        " (some present CPUs are offline: online all cores for CO tuning)"
    };
    let mut map = BTreeMap::new();
    for (&ccd, members) in &groups {
        let os_ids: Vec<u32> = members.iter().map(|(_, os)| *os).collect();
        let slots = match derive_group_slots(&os_ids, hw.all_online) {
            Some(slots) => slots,
            None => fuse_group_slots(cmds, smn, ccd, os_ids.len(), offline_hint)?,
        };
        for ((id, _), slot) in members.iter().zip(slots) {
            map.insert(*id, SlotAddr { ccd, slot });
        }
    }
    Ok(map)
}

/// Logical CCD i must be physical CCD i: the populated sites are exactly `0..n`.
fn verify_physical_ccds(
    cmds: &CommandSet,
    hw: &HwTopology,
    smn: &dyn SmnAccess,
    n: usize,
) -> Result<(), HwError> {
    let name = cmds.codename;
    let want: BTreeSet<u8> = (0..n).filter_map(|i| u8::try_from(i).ok()).collect();
    if !cmds.chiplet {
        // A monolithic die is CCD 0.
        return if n == 1 {
            Ok(())
        } else {
            Err(HwError::Unsupported(format!(
                "{name} is a single die but the topology shows {n} L3 groups: per-core CO stays \
                 disabled instead of guessing addresses"
            )))
        };
    }
    let (physical, source) = match (&hw.physical_ccds, cmds.ccd_fuse) {
        (Some(tccd), _) if !tccd.is_empty() => (tccd.clone(), "k10temp Tccd sensors"),
        (_, Some(fuse)) => {
            let present = smn.read(fuse.present)?;
            let down = smn.read(fuse.down)?;
            if present == u32::MAX || down == u32::MAX {
                return Err(HwError::Unsupported(format!(
                    "the {name} CCD enable fuses are unreadable (all ones): per-core CO stays \
                     disabled instead of guessing addresses"
                )));
            }
            let map = CcdFuse::enabled(present, down);
            let set = (0u8..8).filter(|i| map & (1 << i) != 0).collect();
            (set, "CCD enable fuses")
        }
        _ => {
            return Err(HwError::Unsupported(format!(
                "cannot verify which physical CCDs of {name} are populated (no k10temp Tccd \
                 sensors, no verified CCD fuse): per-core CO stays disabled instead of guessing \
                 addresses"
            )));
        }
    };
    if physical == want {
        return Ok(());
    }
    Err(HwError::Unsupported(format!(
        "the {source} show physical CCDs {physical:?} but the CO addressing assumes {want:?}: \
         per-core CO stays disabled instead of writing to the wrong CCD"
    )))
}

/// Slots this group's numbering proves by itself; `None` means read the fuse.
fn derive_group_slots(os_ids: &[u32], holes_trusted: bool) -> Option<Vec<u8>> {
    let first_window = os_ids.first().map(|id| id / SLOTS_PER_CCD)?;
    if os_ids.iter().any(|id| id / SLOTS_PER_CCD != first_window) {
        // Spans windows: renumbered (a per-CCD-compacting firmware keeps the window stride).
        return None;
    }
    let rel: Vec<u8> = os_ids.iter().map(|id| slot_of(*id)).collect();
    let prefix = rel.iter().zip(0u8..).all(|(r, i)| *r == i);
    if prefix {
        // 0..n-1 is ambiguous unless the CCD is full.
        return (rel.len() == SLOTS_PER_CCD as usize).then_some(rel);
    }
    holes_trusted.then_some(rel)
}

/// This CCD's live physical slots from its core-disable fuse.
fn fuse_group_slots(
    cmds: &CommandSet,
    smn: &dyn SmnAccess,
    ccd: u8,
    want: usize,
    offline_hint: &str,
) -> Result<Vec<u8>, HwError> {
    let name = cmds.codename;
    let Some(fuse) = cmds.core_fuse else {
        return Err(HwError::Unsupported(format!(
            "core ids on this CPU are renumbered and no core-disable fuse address is verified for \
             {name}, so the fused-off slots cannot be located: per-core CO stays disabled instead of \
             writing to the wrong cores{offline_hint}"
        )));
    };
    if ccd != 0 && fuse.die_wide {
        return Err(HwError::Unsupported(format!(
            "the {name} core-disable fuse covers the whole die, but the topology shows CCD {ccd}: \
             per-core CO stays disabled instead of writing to the wrong cores"
        )));
    }
    let addr = fuse.addr + (u32::from(ccd) << CCD_FUSE_SHIFT);
    let word = smn.read(addr).map_err(|e| {
        HwError::Unsupported(format!(
            "core ids on this CPU are renumbered and the CCD-{ccd} core-disable fuse read ({addr:#010x}) \
             failed: {e}; per-core CO stays disabled instead of writing to the wrong cores"
        ))
    })?;
    if word == u32::MAX {
        return Err(HwError::Unsupported(format!(
            "the CCD-{ccd} core-disable fuse ({addr:#010x}) is unreadable (all ones): per-core CO \
             stays disabled instead of writing to the wrong cores"
        )));
    }
    let disabled = (word >> fuse.shift) & 0xFF;
    let live: Vec<u8> = (0u8..8).filter(|s| disabled & (1 << s) == 0).collect();
    if live.len() == want {
        return Ok(live);
    }
    Err(HwError::Unsupported(format!(
        "core ids on this CPU are renumbered and the CCD-{ccd} core-disable fuse disagrees with the OS: \
         fuse {disabled:#04x} leaves {} live slots {live:?} but the OS reports {want} cores: per-core CO \
         stays disabled instead of writing to the wrong cores{offline_hint}",
        live.len()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::command_set;
    use crate::emulator::SmuEmulator;
    use crate::testutil::hw_topology;
    use zc_hw::Codename;

    fn map_of(
        codename: Codename,
        cores: &[(u32, u8)],
        live: &[(u8, &[u8])],
    ) -> Result<(BTreeMap<CoreId, SlotAddr>, SmuEmulator), HwError> {
        let hw = hw_topology(codename, cores, true);
        let emu = SmuEmulator::new(codename)?.with_live_slots(live);
        let cmds = command_set(codename).ok_or_else(|| HwError::Other("no set".into()))?;
        let map = build_core_map(&cmds, &hw, &emu)?;
        Ok((map, emu))
    }

    fn slots(map: &BTreeMap<CoreId, SlotAddr>) -> Vec<(u8, u8)> {
        map.values().map(|a| (a.ccd, a.slot)).collect()
    }

    const FULL: &[u8] = &[0, 1, 2, 3, 4, 5, 6, 7];

    #[test]
    fn full_ccd_is_identity_without_smn_traffic() -> Result<(), HwError> {
        let cores: Vec<(u32, u8)> = (0..8).map(|c| (c, 0)).collect();
        let (map, emu) = map_of(Codename::Zen4Raphael, &cores, &[(0, FULL)])?;
        assert_eq!(slots(&map), (0..8).map(|s| (0, s)).collect::<Vec<_>>());
        assert!(emu.ops().is_empty());
        Ok(())
    }

    #[test]
    fn internal_holes_prove_physical_numbering() -> Result<(), HwError> {
        // 7900X3D-like: kernel core ids 0,1,2,4,5,6 | 8,9,10,12,13,15.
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
        let (map, emu) = map_of(Codename::Zen4Raphael, &cores, &[])?;
        assert_eq!(
            slots(&map),
            [
                (0, 0),
                (0, 1),
                (0, 2),
                (0, 4),
                (0, 5),
                (0, 6),
                (1, 0),
                (1, 1),
                (1, 2),
                (1, 4),
                (1, 5),
                (1, 7)
            ]
        );
        assert!(emu.fuse_reads().is_empty());
        Ok(())
    }

    #[test]
    fn renumbered_5600x_maps_onto_the_fused_live_slots() -> Result<(), HwError> {
        let cores: Vec<(u32, u8)> = (0..6).map(|c| (c, 0)).collect();
        let (map, emu) = map_of(Codename::Zen3Vermeer, &cores, &[(0, &[0, 1, 4, 5, 6, 7])])?;
        assert_eq!(
            slots(&map),
            [(0, 0), (0, 1), (0, 4), (0, 5), (0, 6), (0, 7)]
        );
        assert_eq!(emu.fuse_reads(), vec![0x3008_1D98]);
        assert!(emu.sent().is_empty(), "discovery sends no mailbox commands");
        Ok(())
    }

    #[test]
    fn renumbered_two_ccd_part_reads_each_fuse() -> Result<(), HwError> {
        let cores: Vec<(u32, u8)> = (0..12).map(|c| (c, u8::from(c >= 6))).collect();
        let (map, emu) = map_of(
            Codename::Zen5GraniteRidge,
            &cores,
            &[(0, &[0, 1, 2, 3, 6, 7]), (1, &[0, 1, 4, 5, 6, 7])],
        )?;
        assert_eq!(
            slots(&map),
            [
                (0, 0),
                (0, 1),
                (0, 2),
                (0, 3),
                (0, 6),
                (0, 7),
                (1, 0),
                (1, 1),
                (1, 4),
                (1, 5),
                (1, 6),
                (1, 7)
            ]
        );
        assert_eq!(emu.fuse_reads(), vec![0x304A_03DC, 0x304A_03DC + (1 << 25)]);
        Ok(())
    }

    #[test]
    fn offline_cpus_distrust_holes_and_read_the_fuse() -> Result<(), HwError> {
        let cores = [(0, 0), (1, 0), (2, 0), (4, 0), (5, 0), (6, 0)];
        let hw = hw_topology(Codename::Zen4Raphael, &cores, false);
        let emu =
            SmuEmulator::new(Codename::Zen4Raphael)?.with_live_slots(&[(0, &[0, 1, 2, 4, 5, 6])]);
        let cmds =
            command_set(Codename::Zen4Raphael).ok_or_else(|| HwError::Other("no set".into()))?;
        let map = build_core_map(&cmds, &hw, &emu)?;
        assert_eq!(emu.fuse_reads(), vec![0x3008_1CD0]);
        assert_eq!(map.get(&CoreId(3)), Some(&SlotAddr { ccd: 0, slot: 4 }));
        Ok(())
    }

    #[test]
    fn fuse_disagreeing_with_the_os_refuses() {
        let cores: Vec<(u32, u8)> = (0..6).map(|c| (c, 0)).collect();
        let err = map_of(Codename::Zen3Vermeer, &cores, &[(0, FULL)])
            .err()
            .map(|e| e.to_string());
        let msg = err.unwrap_or_default();
        assert!(
            msg.contains("disagrees with the OS")
                && msg.contains("8 live slots")
                && msg.contains("6 cores"),
            "{msg}"
        );
    }

    #[test]
    fn unreadable_fuse_refuses() {
        let cores: Vec<(u32, u8)> = (0..6).map(|c| (c, 0)).collect();
        let err = map_of(Codename::Zen3Vermeer, &cores, &[]).err();
        assert!(
            matches!(&err, Some(HwError::Unsupported(m)) if m.contains("fuse read")),
            "{err:?}"
        );
    }

    #[test]
    fn die_without_a_verified_fuse_refuses_a_renumbered_ccd() {
        let cores: Vec<(u32, u8)> = (0..6).map(|c| (c, 0)).collect();
        let err = map_of(Codename::Zen4Phoenix, &cores, &[(0, FULL)]).err();
        assert!(
            matches!(&err, Some(HwError::Unsupported(m)) if m.contains("Phoenix")),
            "{err:?}"
        );
    }

    #[test]
    fn cezanne_die_wide_fuse_shifted_and_single_ccd_only() -> Result<(), HwError> {
        let cores: Vec<(u32, u8)> = (0..6).map(|c| (c, 0)).collect();
        let (map, emu) = map_of(Codename::Zen3Cezanne, &cores, &[(0, &[2, 3, 4, 5, 6, 7])])?;
        assert_eq!(
            slots(&map),
            [(0, 2), (0, 3), (0, 4), (0, 5), (0, 6), (0, 7)]
        );
        assert_eq!(emu.fuse_reads(), vec![0x0005_D448]);

        let two: Vec<(u32, u8)> = (0..12).map(|c| (c, u8::from(c >= 6))).collect();
        let err = map_of(Codename::Zen3Cezanne, &two, &[(0, &[2, 3, 4, 5, 6, 7])]).err();
        assert!(matches!(&err, Some(HwError::Unsupported(_))), "{err:?}");
        Ok(())
    }

    #[test]
    fn heterogeneous_dies_refuse_instead_of_guessing() -> Result<(), HwError> {
        let cores: Vec<(u32, u8)> = (0..6).map(|c| (c, 0)).collect();
        for codename in [
            Codename::Zen4Phoenix2,
            Codename::Zen5StrixPoint,
            Codename::Zen5StrixHalo,
        ] {
            let hw = hw_topology(codename, &cores, true);
            let emu = SmuEmulator::new(codename)?;
            let cmds = command_set(codename).ok_or_else(|| HwError::Other("no set".into()))?;
            let err = build_core_map(&cmds, &hw, &emu).err();
            assert!(
                matches!(err, Some(HwError::Unsupported(_))),
                "{codename}: {err:?}"
            );
            assert!(emu.ops().is_empty());
        }
        // No L3 information: the CCD of a core is a guess.
        let mut hw = hw_topology(Codename::Zen4Raphael, &cores, true);
        hw.cores[0].l3_id = None;
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?;
        let cmds =
            command_set(Codename::Zen4Raphael).ok_or_else(|| HwError::Other("no set".into()))?;
        assert!(matches!(
            build_core_map(&cmds, &hw, &emu),
            Err(HwError::Unsupported(_))
        ));
        Ok(())
    }

    #[test]
    fn logical_ccds_must_be_physical_ccds_0_to_n() -> Result<(), HwError> {
        let raphael =
            command_set(Codename::Zen4Raphael).ok_or_else(|| HwError::Other("no set".into()))?;
        let one: Vec<(u32, u8)> = (0..8).map(|c| (c, 0)).collect();
        let two: Vec<(u32, u8)> = (0..16).map(|c| (c, u8::from(c >= 8))).collect();

        // k10temp shows only Tccd2: the one populated site is physical CCD 1.
        let mut hw = hw_topology(Codename::Zen4Raphael, &one, true);
        hw.physical_ccds = Some([1].into());
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?;
        assert!(matches!(
            build_core_map(&raphael, &hw, &emu),
            Err(HwError::Unsupported(_))
        ));

        // Without k10temp, the Zen 4 CCD fuses decide.
        let (present, down) = (0x0005_D3BC, 0x0005_D3C0);
        let mut hw = hw_topology(Codename::Zen4Raphael, &two, true);
        hw.physical_ccds = None;
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?.with_live_slots(&[(0, FULL), (1, FULL)]);
        emu.preset_reg(present, 0b11 << 22);
        emu.preset_reg(down, 0);
        assert_eq!(build_core_map(&raphael, &hw, &emu)?.len(), 16);
        // CCD 0 marked down, CCD 1 present: a single-CCD part on site 1.
        let mut hw = hw_topology(Codename::Zen4Raphael, &one, true);
        hw.physical_ccds = None;
        let emu = SmuEmulator::new(Codename::Zen4Raphael)?;
        emu.preset_reg(present, (0b11 << 22) | (0b01 << 30));
        emu.preset_reg(down, 0);
        assert!(matches!(
            build_core_map(&raphael, &hw, &emu),
            Err(HwError::Unsupported(_))
        ));

        // No k10temp and no verified CCD fuse: refuse.
        let vermeer =
            command_set(Codename::Zen3Vermeer).ok_or_else(|| HwError::Other("no set".into()))?;
        let mut hw = hw_topology(Codename::Zen3Vermeer, &one, true);
        hw.physical_ccds = None;
        let emu = SmuEmulator::new(Codename::Zen3Vermeer)?;
        assert!(matches!(
            build_core_map(&vermeer, &hw, &emu),
            Err(HwError::Unsupported(_))
        ));
        Ok(())
    }
}
