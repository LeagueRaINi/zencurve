//! Facts about the machine for `/api/system`, the console and `probe`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde::Serialize;

fn read_trim(path: impl AsRef<Path>) -> Option<String> {
    let s = fs::read_to_string(path).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Bios {
    pub vendor: Option<String>,
    pub version: Option<String>,
    pub date: Option<String>,
    pub board: Option<String>,
}

pub fn bios() -> Bios {
    let dmi = |f: &str| read_trim(format!("/sys/class/dmi/id/{f}"));
    Bios {
        vendor: dmi("bios_vendor"),
        version: dmi("bios_version"),
        date: dmi("bios_date"),
        board: dmi("board_name"),
    }
}

/// The configured speed in MHz of one SMBIOS memory device (type 17) structure; `None`
/// for an empty slot or a structure too short to say. 0: installed, speed unknown.
fn configured_memory_speed(raw: &[u8]) -> Option<u32> {
    let word = |at: usize| Some(u16::from_le_bytes([*raw.get(at)?, *raw.get(at + 1)?]));
    let len = usize::from(*raw.get(1)?).min(raw.len());
    // Size 0: no module in this slot.
    if len < 0x0E || word(0x0C)? == 0 {
        return None;
    }
    // Configured speed (SMBIOS 2.7); 0xFFFF: in the extended field (3.3). Older tables
    // only have the module's own speed.
    let speed = match len {
        0x22.. => word(0x20)?,
        0x17.. => word(0x15)?,
        _ => 0,
    };
    if speed == u16::MAX && len >= 0x5C {
        let bytes = raw.get(0x58..0x5C)?;
        return Some(u32::from_le_bytes(bytes.try_into().ok()?));
    }
    Some(u32::from(speed))
}

/// What the memory modules run at (MHz, one entry per installed module, in slot order),
/// from the firmware's SMBIOS tables; `None` when they cannot be read. A change of the
/// memory profile (EXPO on or off, another speed) shows here.
pub fn memory_speeds() -> Option<Vec<u32>> {
    let mut slots: Vec<(u32, u32)> = fs::read_dir("/sys/firmware/dmi/entries")
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name();
            let instance: u32 = name.to_str()?.strip_prefix("17-")?.parse().ok()?;
            let raw = fs::read(e.path().join("raw")).ok()?;
            Some((instance, configured_memory_speed(&raw)?))
        })
        .collect();
    if slots.is_empty() {
        return None;
    }
    slots.sort_unstable();
    Some(slots.into_iter().map(|(_, mhz)| mhz).collect())
}

pub fn kernel_release() -> Option<String> {
    read_trim("/proc/sys/kernel/osrelease")
}

pub fn hostname() -> Option<String> {
    read_trim("/proc/sys/kernel/hostname")
}

/// Local IPv4 addresses (excluding loopback) from `/proc/net/fib_trie` content: the
/// address line above each `/32 host LOCAL` entry.
pub fn ipv4_addresses_from_fib_trie(text: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    let mut last: Option<&str> = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some(addr) = t.strip_prefix("|-- ") {
            last = Some(addr.trim());
        } else if t.starts_with("/32 host LOCAL")
            && let Some(addr) = last
            && !addr.starts_with("127.")
        {
            out.insert(addr.to_owned());
        }
    }
    out.into_iter().collect()
}

pub fn addresses() -> Vec<String> {
    fs::read_to_string("/proc/net/fib_trie")
        .map(|t| ipv4_addresses_from_fib_trie(&t))
        .unwrap_or_default()
}

/// Secure Boot from the EFI variable: `Some(true)` on, `Some(false)` off, `None` unknown
/// (legacy boot or no efivarfs).
pub fn secure_boot() -> Option<bool> {
    let dir = Path::new("/sys/firmware/efi/efivars");
    let entries = fs::read_dir(dir).ok()?;
    for e in entries.filter_map(Result::ok) {
        if e.file_name().to_string_lossy().starts_with("SecureBoot-") {
            let data = fs::read(e.path()).ok()?;
            // 4 bytes of attributes, then the value.
            return data.get(4).map(|v| *v == 1);
        }
    }
    None
}

/// `OsIndicationsSupported` from efivarfs (4 bytes of attributes, then a u64 little-endian)
/// has bit 0, EFI_OS_INDICATIONS_BOOT_TO_FW_UI: the firmware can be asked to open its setup
/// at the next boot.
fn boots_to_firmware_ui(var: &[u8]) -> bool {
    var.get(4..12)
        .and_then(|b| <[u8; 8]>::try_from(b).ok())
        .is_some_and(|b| u64::from_le_bytes(b) & 1 == 1)
}

/// Whether `systemctl reboot --firmware-setup` can work here: false without EFI, or
/// without the firmware's support.
pub fn firmware_setup() -> bool {
    fs::read(
        "/sys/firmware/efi/efivars/OsIndicationsSupported-8be4df61-93ca-11d2-aa0d-00e098032b8c",
    )
    .is_ok_and(|var| boots_to_firmware_ui(&var))
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct WatchdogDevice {
    pub device: Option<String>,
    pub timeout_s: Option<u64>,
}

/// The first hardware watchdog: its driver name (e.g. `sp5100-tco`) and timeout.
pub fn watchdog_device() -> WatchdogDevice {
    let dir = Path::new("/sys/class/watchdog/watchdog0");
    if !dir.exists() {
        return WatchdogDevice::default();
    }
    let driver = fs::read_link(dir.join("device/driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| read_trim(dir.join("identity")));
    WatchdogDevice {
        device: driver,
        timeout_s: read_trim(dir.join("timeout")).and_then(|t| t.parse().ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fib_trie_yields_local_ipv4_addresses_without_loopback() {
        let trie = "Main:\n  +-- 0.0.0.0/0 3 0 5\n     |-- 0.0.0.0\n        /0 universe UNICAST\n     +-- 127.0.0.0/8 2 0 2\n        +-- 127.0.0.0/31 1 0 0\n           |-- 127.0.0.1\n              /32 host LOCAL\n     +-- 192.168.1.0/24 2 0 2\n        |-- 192.168.1.0\n           /24 link UNICAST\n        |-- 192.168.1.50\n           /32 host LOCAL\n        |-- 192.168.1.255\n           /32 link BROADCAST\nLocal:\n        |-- 192.168.1.50\n           /32 host LOCAL\n";
        assert_eq!(ipv4_addresses_from_fib_trie(trie), vec!["192.168.1.50"]);
    }

    #[test]
    fn boot_to_firmware_setup_is_bit_0_of_the_u64_after_the_attributes() {
        let var = |value: u64| {
            let mut v = 0x6u32.to_le_bytes().to_vec(); // BS+RT
            v.extend(value.to_le_bytes());
            v
        };
        assert!(boots_to_firmware_ui(&var(0x1)));
        assert!(boots_to_firmware_ui(&var(0x4b)));
        // Bit 0 of the attributes, or of a higher byte of the value, is not it.
        assert!(!boots_to_firmware_ui(&var(0x100)));
        let mut attributes_only = var(0);
        attributes_only[0] = 0x7;
        assert!(!boots_to_firmware_ui(&attributes_only));
        assert!(!boots_to_firmware_ui(&var(0x1)[..11]), "cut short");
        assert!(!boots_to_firmware_ui(&[]));
    }
}
