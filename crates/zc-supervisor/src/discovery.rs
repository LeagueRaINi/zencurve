//! Finding the supervisor's tty: Espressif USB-Serial-JTAG ports first, then every other
//! `ttyACM*` (each candidate must still answer `HELLO`).

use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Espressif's USB-Serial-JTAG controller (ESP32-S3/C3/C6 native USB).
pub const ESPRESSIF_VID_PID: (u16, u16) = (0x303a, 0x1001);

/// Where to look. [`Discovery::system`] is the real system; tests point it at a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    /// udev's stable names (`usb-Espressif_USB_JTAG_serial_debug_unit_<mac>-if00`).
    pub by_id_dir: PathBuf,
    /// Directory holding `ttyACM*`.
    pub dev_dir: PathBuf,
    /// `/sys/class/tty`: `<name>/device` is the USB interface, its parent the USB device
    /// with `idVendor`/`idProduct`.
    pub sys_class_tty: PathBuf,
    /// How long a candidate may take to answer `HELLO`.
    pub probe_timeout: Duration,
}

/// A tty worth probing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    /// The USB device is 303a:1001.
    pub espressif: bool,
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

    /// Ttys to probe, best first: Espressif ports named in `by-id`, Espressif `ttyACM*`,
    /// then the remaining `ttyACM*`. Missing directories are empty, not errors.
    pub fn candidates(&self) -> io::Result<Vec<Candidate>> {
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

        let mut espressif = Vec::new();
        let mut others = Vec::new();
        for path in by_id.into_iter().chain(acm) {
            if espressif
                .iter()
                .chain(&others)
                .any(|c: &Candidate| c.path == path)
            {
                continue;
            }
            let is_esp = path
                .file_name()
                .and_then(|n| usb_ids(&self.sys_class_tty.join(n)))
                .is_some_and(|ids| ids == ESPRESSIF_VID_PID);
            let candidate = Candidate {
                path,
                espressif: is_esp,
            };
            if is_esp {
                espressif.push(candidate)
            } else {
                others.push(candidate)
            }
        }
        // by-id names are not filtered by VID:PID above; keep only ttyACM among the others
        // (a by-id link to a USB-serial adapter or modem is not ours to poke).
        others.retain(|c| {
            c.path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("ttyACM"))
        });
        espressif.extend(others);
        Ok(espressif)
    }
}

/// `(idVendor, idProduct)` of the USB device behind `/sys/class/tty/<name>`.
fn usb_ids(tty: &Path) -> Option<(u16, u16)> {
    let interface = std::fs::canonicalize(tty.join("device")).ok()?;
    let usb_device = interface.parent()?;
    let read = |file: &str| {
        let text = std::fs::read_to_string(usb_device.join(file)).ok()?;
        u16::from_str_radix(text.trim(), 16).ok()
    };
    Some((read("idVendor")?, read("idProduct")?))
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
