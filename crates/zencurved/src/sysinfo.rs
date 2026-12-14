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

/// This machine's identity: the DMI product UUID, else the board serial (empty if
/// neither is readable). Tells a session saved on another machine apart (M4).
pub fn machine_id() -> String {
    ["product_uuid", "board_serial"]
        .iter()
        .find_map(|f| read_trim(format!("/sys/class/dmi/id/{f}")))
        .unwrap_or_default()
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
}
