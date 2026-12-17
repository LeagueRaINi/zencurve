//! Machine identity (DESIGN.md I11): which board and which CPU this boot runs on.
//!
//! - **Board:** DMI `product_uuid`, else `board_serial`, else the hardware address of a
//!   network adapter on the PCI bus ([`pci_nic_address`]), else vendor + board name only
//!   (weak). Placeholder values ([`PLACEHOLDERS`]) count as absent.
//! - **CPU:** model, family/model/stepping and an instance id:
//!   - `ppin`: `/sys/devices/system/cpu/cpu0/topology/ppin`. The kernel (arch/x86/kernel/cpu/
//!     common.c `ppin_init`) reads the AMD PPIN only when CPUID 0x80000008 EBX bit 23
//!     (`amd_ppin`) is set and `PPIN_CTL` is not locked disabled; otherwise it clears the
//!     flag, and drivers/base/topology.c hides the `ppin` file (visible only when non-zero).
//!   - `fingerprint`: ACPI CPPC `highest_perf` of every core in BIOS core order
//!     (`cpuN/acpi_cppc/highest_perf` of the core's first CPU): the per-core fused ratings
//!     the firmware reports, independent of the cpufreq driver, governor and load. Equal
//!     fingerprints prove nothing (many chips of a model share one); different ones mean
//!     another chip or a firmware change.
//!   - `none`: neither readable.
//!
//! The types and the profile choice live in `zc_core::identity`; this module only reads.

use std::path::{Component, Path};

use zc_core::Topology;
use zc_core::identity::{
    BoardIdKind, BoardIdentity, CpuIdKind, CpuIdentity, MachineIdentity, Secret,
};

use crate::fsutil::{read_trim, sorted_entries, under};
use crate::topology::parse_cpuinfo;

/// Values firmware ships instead of a real UUID or serial (compared trimmed and
/// case-insensitively). Values made of one repeated character (`0000…`, `FFFF…`, `XXXX…`,
/// `----`) are placeholders too, as is the empty string.
pub const PLACEHOLDERS: &[&str] = &[
    // The SMBIOS spec's example UUID, shipped by many boards.
    "03000200-0400-0500-0006-000700080009",
    "default string",
    "to be filled by o.e.m.",
    "to be filled by oem",
    "none",
    "not specified",
    "not applicable",
    "n/a",
    "system serial number",
    "base board serial number",
    "chassis serial number",
    "0123456789",
    "123456789",
];

/// Whether a DMI value is absent in substance.
pub fn is_placeholder(value: &str) -> bool {
    let v = value.trim().to_ascii_lowercase();
    let mut chars = v.chars().filter(|c| *c != '-');
    let repeated = match chars.next() {
        None => true,
        Some(first) => chars.all(|c| c == first),
    };
    repeated || PLACEHOLDERS.contains(&v.as_str())
}

fn dmi(root: &Path, file: &str) -> Option<String> {
    read_trim(&under(root, &format!("/sys/class/dmi/id/{file}")))
}

/// `aa:bb:cc:dd:ee:ff` as its six octets.
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = text.split(':');
    for octet in &mut mac {
        let part = parts.next().filter(|p| p.len() == 2)?;
        *octet = u8::from_str_radix(part, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// Whether `/sys/class/net/<iface>` is an adapter that is part of the PC: its device sits
/// on the PCI bus (wired or wireless) and nothing above it is USB. USB adapters move
/// between PCs; virtual interfaces (loopback, bridges, bonds) have no device at all.
fn on_pci_bus(root: &Path, iface: &Path) -> bool {
    let device = iface.join("device");
    let bus = std::fs::canonicalize(device.join("subsystem")).ok();
    if bus.as_deref().and_then(Path::file_name) != Some("pci".as_ref()) {
        return false;
    }
    // `…/0000:00:14.0/usb1/1-2/…`: a PCI function behind a USB port (never seen, but the
    // rule is "USB never").
    let (Ok(device), Ok(root)) = (std::fs::canonicalize(device), std::fs::canonicalize(root))
    else {
        return false;
    };
    !device
        .strip_prefix(&root)
        .unwrap_or(&device)
        .components()
        .any(|c| match c {
            Component::Normal(name) => name.to_str().is_some_and(|n| {
                n.strip_prefix("usb")
                    .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit()))
            }),
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => false,
        })
}

/// The hardware address that identifies the board when its firmware has no real UUID or
/// serial: of the PCI network adapters with a permanent address (`addr_assign_type` 0, so
/// neither random nor set by software) that is not zero and not locally administered, the
/// lowest, so the choice is the same on every boot.
fn pci_nic_address(root: &Path) -> Option<String> {
    sorted_entries(&under(root, "/sys/class/net"))
        .into_iter()
        .filter(|iface| read_trim(&iface.join("addr_assign_type")).as_deref() == Some("0"))
        .filter_map(|iface| {
            let mac = parse_mac(&read_trim(&iface.join("address"))?)?;
            (mac != [0; 6] && mac[0] & 0x02 == 0 && on_pci_bus(root, &iface)).then_some(mac)
        })
        .min()
        .map(|m| {
            format!(
                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                m[0], m[1], m[2], m[3], m[4], m[5]
            )
        })
}

fn read_board(root: &Path) -> BoardIdentity {
    let vendor = dmi(root, "board_vendor").unwrap_or_default();
    let name = dmi(root, "board_name").unwrap_or_default();
    let real = |file: &str| dmi(root, file).filter(|v| !is_placeholder(v));
    let (id_kind, id) = if let Some(uuid) = real("product_uuid") {
        (
            BoardIdKind::Uuid,
            Some(Secret::new(uuid.to_ascii_lowercase())),
        )
    } else if let Some(serial) = real("board_serial") {
        (BoardIdKind::Serial, Some(Secret::new(serial)))
    } else if let Some(mac) = pci_nic_address(root) {
        (BoardIdKind::Nic, Some(Secret::new(mac)))
    } else {
        (BoardIdKind::Name, None)
    };
    BoardIdentity {
        vendor,
        name,
        id_kind,
        id,
    }
}

/// The CPU instance id: PPIN, else the CPPC ratings, else none.
fn read_cpu_id(root: &Path, topo: &Topology) -> (CpuIdKind, Option<Secret>) {
    let ppin = read_trim(&under(root, "/sys/devices/system/cpu/cpu0/topology/ppin")).filter(|p| {
        p.trim_start_matches("0x")
            .trim_start_matches('0')
            .chars()
            .any(|c| c.is_ascii_hexdigit())
    });
    if let Some(ppin) = ppin {
        return (
            CpuIdKind::Ppin,
            Some(Secret::new(ppin.to_ascii_lowercase())),
        );
    }
    let ratings: Option<Vec<String>> = topo.cores.iter().map(|c| rating_text(root, c)).collect();
    match ratings {
        Some(r) if !r.is_empty() => (
            CpuIdKind::Fingerprint,
            Some(Secret::new(format!("cppc:{}", r.join(",")))),
        ),
        Some(_) | None => (CpuIdKind::None, None),
    }
}

/// A core's rating as the file holds it: ACPI CPPC `highest_perf` of its first CPU (SMT
/// siblings share the core's value).
fn rating_text(root: &Path, core: &zc_core::CoreInfo) -> Option<String> {
    let cpu = core.cpus.first()?;
    let path = under(
        root,
        &format!(
            "/sys/devices/system/cpu/cpu{}/acpi_cppc/highest_perf",
            cpu.0
        ),
    );
    read_trim(&path).filter(|v| v.parse::<u64>().is_ok())
}

/// Every core's factory rating (ACPI CPPC `highest_perf`, higher = better), in `topo`'s
/// core order; None where it cannot be read. Windows and Linux give light work to the
/// highest-rated cores first.
pub fn core_ratings(root: &Path, topo: &Topology) -> Vec<Option<u32>> {
    topo.cores
        .iter()
        .map(|c| rating_text(root, c)?.parse().ok())
        .collect()
}

/// This boot's identity, under `root` (`/` in production). Read it at daemon start, before
/// any SMU write. `topo` gives the BIOS core order.
pub fn read_identity(root: &Path, topo: &Topology) -> MachineIdentity {
    let stepping = std::fs::read_to_string(under(root, "/proc/cpuinfo"))
        .map(|t| parse_cpuinfo(&t).stepping)
        .unwrap_or(0);
    let (id_kind, id) = read_cpu_id(root, topo);
    MachineIdentity {
        board: read_board(root),
        cpu: CpuIdentity {
            model_name: topo.cpu_model.clone(),
            family: topo.family,
            model: topo.model,
            stepping,
            id_kind,
            id,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zc_core::identity::IdStrength;
    use zc_core::{CoreId, CoreInfo, CpuId};

    fn put(root: &Path, rel: &str, text: &str) -> std::io::Result<()> {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, text)
    }

    #[test]
    fn placeholders_fall_through_to_the_next_source() -> std::io::Result<()> {
        for v in [
            "",
            "  ",
            "00000000-0000-0000-0000-000000000000",
            "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
            "03000200-0400-0500-0006-000700080009",
            "Default string",
            "To be filled by O.E.M.",
            "None",
            "Not Specified",
            "System Serial Number",
            "XXXXXXXX",
        ] {
            assert!(is_placeholder(v), "{v:?}");
        }
        assert!(!is_placeholder("a1b2c3d4-0000-4e5f-9a0b-123456789abc"));
        assert!(!is_placeholder("230912345678901"));

        let root = tempfile::tempdir()?;
        let r = root.path();
        put(
            r,
            "sys/class/dmi/id/board_vendor",
            "ASUSTeK COMPUTER INC.\n",
        )?;
        put(r, "sys/class/dmi/id/board_name", "PRIME B650M-K\n")?;
        put(
            r,
            "sys/class/dmi/id/product_uuid",
            "03000200-0400-0500-0006-000700080009\n",
        )?;
        put(r, "sys/class/dmi/id/board_serial", "230912345678901\n")?;
        let b = read_board(r);
        assert_eq!(
            (b.id_kind, b.strength()),
            (BoardIdKind::Serial, IdStrength::Strong)
        );
        put(r, "sys/class/dmi/id/board_serial", "Default string\n")?;
        let b = read_board(r);
        assert_eq!(
            (b.id_kind, b.strength(), b.id),
            (BoardIdKind::Name, IdStrength::Weak, None)
        );
        put(
            r,
            "sys/class/dmi/id/product_uuid",
            "A1B2C3D4-0000-4E5F-9A0B-123456789ABC\n",
        )?;
        let b = read_board(r);
        assert_eq!(
            b.id.as_ref().map(Secret::expose),
            Some("a1b2c3d4-0000-4e5f-9a0b-123456789abc")
        );
        assert!(
            !format!("{b:?}").contains("a1b2"),
            "Debug must not show the id"
        );
        Ok(())
    }

    /// `sys/class/net/<name>` with its `device` on `bus` at `device` (below `sys/devices`).
    fn nic(
        root: &Path,
        name: &str,
        bus: &str,
        device: &str,
        assign_type: &str,
        address: &str,
    ) -> std::io::Result<()> {
        let dev = root.join("sys/devices").join(device);
        let bus_dir = root.join("sys/bus").join(bus);
        std::fs::create_dir_all(&dev)?;
        std::fs::create_dir_all(&bus_dir)?;
        if !dev.join("subsystem").exists() {
            std::os::unix::fs::symlink(&bus_dir, dev.join("subsystem"))?;
        }
        let iface = format!("sys/class/net/{name}");
        put(
            root,
            &format!("{iface}/addr_assign_type"),
            &format!("{assign_type}\n"),
        )?;
        put(root, &format!("{iface}/address"), &format!("{address}\n"))?;
        std::os::unix::fs::symlink(&dev, root.join(&iface).join("device"))
    }

    /// Two PCs of one model whose firmware ships placeholders are told apart by a network
    /// adapter that is part of the PC, and by nothing that can move or change.
    #[test]
    fn a_pci_network_adapter_identifies_a_board_without_uuid_or_serial() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let r = root.path();
        put(
            r,
            "sys/class/dmi/id/board_vendor",
            "ASUSTeK COMPUTER INC.\n",
        )?;
        put(r, "sys/class/dmi/id/board_name", "PRIME B650M-K\n")?;
        put(
            r,
            "sys/class/dmi/id/product_uuid",
            "03000200-0400-0500-0006-000700080009\n",
        )?;
        put(r, "sys/class/dmi/id/board_serial", "Default string\n")?;
        let board = |r: &Path| {
            let b = read_board(r);
            (
                b.id_kind,
                b.strength(),
                b.id.as_ref().map(|id| id.expose().to_owned()),
            )
        };
        let weak = (BoardIdKind::Name, IdStrength::Weak, None);

        // Nothing that may identify the board: loopback (no device), a USB adapter with the
        // lowest address of all, and PCI adapters whose address is random, locally
        // administered or zero.
        put(r, "sys/class/net/lo/addr_assign_type", "0\n")?;
        put(r, "sys/class/net/lo/address", "00:00:00:00:00:00\n")?;
        let usb = "pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.0";
        nic(r, "enx0", "usb", usb, "0", "00:05:1b:00:00:01")?;
        let pci = |n: u8| format!("pci0000:00/0000:0{n}:00.0");
        nic(r, "wlan0", "pci", &pci(1), "1", "04:42:1a:00:00:01")?;
        nic(r, "eth1", "pci", &pci(2), "0", "06:42:1a:00:00:02")?;
        nic(r, "eth2", "pci", &pci(3), "0", "00:00:00:00:00:00")?;
        assert_eq!(board(r), weak);

        // Wired and wireless on the PCI bus both count; the lowest address wins whatever
        // the interfaces are called.
        nic(r, "eth0", "pci", &pci(4), "0", "A8:A1:59:10:20:30")?;
        nic(r, "wlp5s0", "pci", &pci(5), "0", "a8:a1:59:10:20:2f")?;
        let b = read_board(r);
        assert_eq!(
            board(r),
            (
                BoardIdKind::Nic,
                IdStrength::Strong,
                Some("a8:a1:59:10:20:2f".to_owned())
            )
        );
        assert!(
            !format!("{b:?}").contains("a8:a1"),
            "Debug must not show the address"
        );

        // Order: uuid, then serial, then the adapter, then the name alone.
        put(r, "sys/class/dmi/id/board_serial", "230912345678901\n")?;
        assert_eq!(board(r).0, BoardIdKind::Serial);
        put(
            r,
            "sys/class/dmi/id/product_uuid",
            "A1B2C3D4-0000-4E5F-9A0B-123456789ABC\n",
        )?;
        assert_eq!(board(r).0, BoardIdKind::Uuid);
        Ok(())
    }

    /// 7700X ratings by physical core; `cpus(k)` gives core k's logical CPUs.
    fn cppc_machine(root: &Path, cpus: impl Fn(u32) -> Vec<u32>) -> std::io::Result<Topology> {
        let ratings = [166, 161, 166, 156, 151, 161, 146, 156];
        let mut cores = Vec::new();
        for (k, rating) in (0u32..).zip(ratings) {
            let list = cpus(k);
            for cpu in &list {
                put(
                    root,
                    &format!("sys/devices/system/cpu/cpu{cpu}/acpi_cppc/highest_perf"),
                    &format!("{rating}\n"),
                )?;
            }
            cores.push(CoreInfo {
                id: CoreId(u16::try_from(k).unwrap_or(0)),
                cpus: list.into_iter().map(CpuId).collect(),
                ccd: 0,
                ccx: 0,
                max_mhz: None,
            });
        }
        Ok(Topology {
            cpu_model: "AMD Ryzen 7 7700X 8-Core Processor".into(),
            family: 0x19,
            model: 0x61,
            generation: None,
            cores,
            x3d_ccds: vec![],
        })
    }

    #[test]
    fn fingerprint_follows_bios_cores_not_cpu_numbers() -> std::io::Result<()> {
        let smt_split = tempfile::tempdir()?;
        let smt_paired = tempfile::tempdir()?;
        let no_smt = tempfile::tempdir()?;
        let a = read_identity(
            smt_split.path(),
            &cppc_machine(smt_split.path(), |k| vec![k, k + 8])?,
        );
        let b = read_identity(
            smt_paired.path(),
            &cppc_machine(smt_paired.path(), |k| vec![2 * k, 2 * k + 1])?,
        );
        let c = read_identity(no_smt.path(), &cppc_machine(no_smt.path(), |k| vec![k])?);
        assert_eq!(a.cpu.id_kind, CpuIdKind::Fingerprint);
        assert_eq!(
            a.cpu.id.as_ref().map(Secret::expose),
            Some("cppc:166,161,166,156,151,161,146,156")
        );
        assert_eq!((&a.cpu, &a.cpu), (&b.cpu, &c.cpu));

        // A PPIN wins over the ratings; no ratings and no PPIN is `none`.
        put(
            smt_split.path(),
            "sys/devices/system/cpu/cpu0/topology/ppin",
            "0x2a1b3c4d5e6f7081\n",
        )?;
        let p = read_identity(
            smt_split.path(),
            &cppc_machine(smt_split.path(), |k| vec![k, k + 8])?,
        );
        assert_eq!(p.cpu.id_kind, CpuIdKind::Ppin);
        let empty = tempfile::tempdir()?;
        let topo = cppc_machine(no_smt.path(), |k| vec![k])?;
        assert_eq!(
            read_identity(empty.path(), &topo).cpu.id_kind,
            CpuIdKind::None
        );
        Ok(())
    }
}
