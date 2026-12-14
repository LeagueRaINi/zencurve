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
//! Gated on the generation's verified classic layout (`uniform_8core_ccds`); other dies and
//! dense groups (> 8 cores per L3) keep the legacy core-id addressing.

use std::collections::BTreeMap;

use zc_core::{CoreId, HwError};
use zc_hw::{HwTopology, SmnAccess};

use crate::commands::{CCD_FUSE_SHIFT, CommandSet};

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

/// Builds the map for every core of `hw`. Reads core-disable fuses over `smn` only when the
/// numbering does not prove itself.
pub fn build_core_map(
    cmds: &CommandSet,
    hw: &HwTopology,
    smn: &dyn SmnAccess,
) -> Result<BTreeMap<CoreId, SlotAddr>, HwError> {
    let cores: Vec<(CoreId, u32, u8)> = hw
        .topology
        .cores
        .iter()
        .zip(&hw.cores)
        .map(|(info, h)| (info.id, h.os_core_id, info.ccd))
        .collect();
    let by_l3 = hw.cores.iter().all(|c| c.l3_id.is_some());
    let window = |os: u32| u8::try_from(os / SLOTS_PER_CCD).unwrap_or(u8::MAX);
    let legacy = || -> BTreeMap<CoreId, SlotAddr> {
        cores
            .iter()
            .map(|&(id, os, ccd)| {
                (
                    id,
                    SlotAddr {
                        ccd: if by_l3 { ccd } else { window(os) },
                        slot: slot_of(os),
                    },
                )
            })
            .collect()
    };
    if cores.is_empty() || !cmds.uniform_8core_ccds {
        return Ok(legacy());
    }

    // Group by encode-CCD (L3 CCD when every core has one, else the core-id window),
    // core ids ascending within each group.
    let mut groups: BTreeMap<u8, Vec<(CoreId, u32)>> = BTreeMap::new();
    for &(id, os, ccd) in &cores {
        groups
            .entry(if by_l3 { ccd } else { window(os) })
            .or_default()
            .push((id, os));
    }
    for members in groups.values_mut() {
        members.sort_by_key(|(_, os)| *os);
    }
    if groups.values().any(|m| m.len() > SLOTS_PER_CCD as usize) {
        return Ok(legacy());
    }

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
        assert!(
            matches!(&err, Some(HwError::Unsupported(m)) if m.contains("CCD 1")),
            "{err:?}"
        );
        Ok(())
    }

    #[test]
    fn heterogeneous_dies_keep_legacy_addressing() -> Result<(), HwError> {
        let cores: Vec<(u32, u8)> = (0..6).map(|c| (c, 0)).collect();
        let (map, emu) = map_of(Codename::Zen5StrixPoint, &cores, &[])?;
        assert_eq!(slots(&map), (0..6).map(|s| (0, s)).collect::<Vec<_>>());
        assert!(emu.ops().is_empty());
        Ok(())
    }
}
