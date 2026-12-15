//! Finding the supervisor's tty: only ports of an Espressif USB device (each must still
//! answer `HELLO`). Nothing else is ever opened: other `ttyACM` devices (a MicroPython
//! board, a modem) may act on what they receive.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Espressif's USB vendor id (any product: USB-Serial-JTAG, TinyUSB CDC).
pub const ESPRESSIF_VID: u16 = 0x303a;

/// Where to look. [`Discovery::system`] is the real system; tests point it at a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    /// udev's stable names (`usb-Espressif_USB_JTAG_serial_debug_unit_<mac>-if00`).
    pub by_id_dir: PathBuf,
    /// Directory holding `ttyACM*`.
    pub dev_dir: PathBuf,
    /// `/sys/class/tty`: `<name>/device` is the USB interface, its parent the USB device
    /// with `idVendor`.
    pub sys_class_tty: PathBuf,
    /// How long a candidate may take to answer `HELLO`.
    pub probe_timeout: Duration,
}

impl Discovery {
    pub fn system() -> Self {
        Self {
            by_id_dir: PathBuf::from("/dev/serial/by-id"),
            dev_dir: PathBuf::from("/dev"),
            sys_class_tty: PathBuf::from("/sys/class/tty"),
            probe_timeout: Duration::from_secs(1),
        }
    }

    /// Ttys to probe, best first: Espressif ports named in `by-id`, then Espressif
    /// `ttyACM*`. A port without readable USB metadata is not probed. Missing directories
    /// are empty, not errors.
    pub fn candidates(&self) -> io::Result<Vec<PathBuf>> {
        let mut by_id = Vec::new();
        for link in sorted_entries(&self.by_id_dir, |_| true)? {
            let target = match std::fs::read_link(&link) {
                Ok(t) => normalize(&self.by_id_dir.join(t)),
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => link, // not a symlink
                Err(e) => return Err(e),
            };
            by_id.push(target);
        }
        let acm = sorted_entries(&self.dev_dir, |name| name.starts_with("ttyACM"))?;

        let mut espressif: Vec<PathBuf> = Vec::new();
        for path in by_id.into_iter().chain(acm) {
            if espressif.contains(&path) {
                continue;
            }
            if self.vendor_of(&path) == Some(ESPRESSIF_VID) {
                espressif.push(path);
            }
        }
        Ok(espressif)
    }

    /// USB vendor id of the device currently behind the tty named like `path`'s last
    /// component; `None` without readable USB metadata.
    pub(crate) fn vendor_of(&self, path: &Path) -> Option<u16> {
        usb_vendor(&self.sys_class_tty.join(path.file_name()?))
    }
}

/// `idVendor` of the USB device behind `/sys/class/tty/<name>`.
fn usb_vendor(tty: &Path) -> Option<u16> {
    let interface = std::fs::canonicalize(tty.join("device")).ok()?;
    let text = std::fs::read_to_string(interface.parent()?.join("idVendor")).ok()?;
    u16::from_str_radix(text.trim(), 16).ok()
}

fn sorted_entries(dir: &Path, keep: impl Fn(&str) -> bool) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(&keep) {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

/// Lexical `.`/`..` removal (udev's by-id links are `../../ttyACM0`). Does not follow
/// symlinks, so the result still names the device node, not what it may point to.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}
