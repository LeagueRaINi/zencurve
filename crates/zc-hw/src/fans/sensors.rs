//! Temperature sources for fan curves: every hwmon temperature input.
//!
//! `cpu` is the k10temp Tctl input, the same file the tuner's thermal guard reads
//! ([`crate::telemetry`]). Every other input is `<chip>[-<instance>]-temp<n>`:
//! - `<chip>`: the hwmon `name` with anything but `[A-Za-z0-9_]` turned into `_`;
//! - `<instance>`: the bus address of the device (`0-0050` for a DIMM's SPD hub on SMBus 0,
//!   `0000-02-00-0` for the NVMe drive in PCI slot 02:00.0, `isa0290` for a Super I/O chip),
//!   taken from the first component of the device's sysfs path, leaf upwards, that carries
//!   one (`nvme0`, numbered in probe order, is skipped). Always present for chips that come
//!   in multiples (`spd5118`, `jc42`, `nvme`, `drivetemp`), otherwise only when two chips
//!   share a name. Bus addresses do not change between boots or with hwmon renumbering.

use std::path::{Path, PathBuf};

use crate::fsutil::{numeric_suffix, read_trim, sorted_entries, under};
use crate::telemetry::{cpu_hwmon_dir, tctl_input};

/// Chips that are normally present more than once: always instance-qualified.
const MULTI_INSTANCE: [&str; 4] = ["spd5118", "jc42", "nvme", "drivetemp"];

/// A temperature source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempSensor {
    pub id: String,
    /// hwmon `name` (`k10temp` for `cpu`).
    pub chip: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    Cpu,
    Hwmon {
        chip: String,
        /// Bus-address component of the device path.
        device: Option<String>,
        /// `temp<n>_input`.
        input: String,
    },
}

/// The machine's temperature sources. `Send + Sync`.
#[derive(Debug)]
pub struct Sensors {
    root: PathBuf,
    list: Vec<(TempSensor, Source)>,
}

/// The bus address of the device behind a hwmon directory.
fn device_identity(dir: &Path) -> Option<String> {
    let path = std::fs::canonicalize(dir.join("device")).ok()?;
    path.components()
        .rev()
        .filter_map(|c| c.as_os_str().to_str())
        .take_while(|c| *c != "devices")
        .find(|c| c.contains([':', '-', '.']))
        .or_else(|| path.file_name().and_then(|n| n.to_str()))
        .map(str::to_owned)
}

/// `nct6775.656` -> `isa0290`; anything else with `[^A-Za-z0-9]` -> `-`.
fn instance_tag(device: &str) -> String {
    if !device.contains(':')
        && let Some((drv, port)) = device.split_once('.')
        && drv.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && let Ok(port) = port.parse::<u32>()
    {
        return format!("isa{port:04x}");
    }
    device
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn chip_tag(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn read_celsius(path: &Path) -> Option<f32> {
    #[allow(clippy::cast_precision_loss)]
    read_trim(path)?
        .parse::<i64>()
        .ok()
        .map(|m| m as f32 / 1000.0)
}

impl Sensors {
    /// Every temperature input under `root` (`/` in production), `cpu` first when present.
    pub fn discover(root: &Path) -> Sensors {
        let cpu_dir = cpu_hwmon_dir(root);
        let cpu_input = cpu_dir.as_deref().and_then(tctl_input);
        let mut list = Vec::new();
        if let (Some(dir), Some(_)) = (&cpu_dir, &cpu_input) {
            let chip = read_trim(&dir.join("name")).unwrap_or_default();
            list.push((
                TempSensor {
                    id: "cpu".into(),
                    chip,
                    label: Some("CPU (Tctl)".into()),
                },
                Source::Cpu,
            ));
        }

        let chips: Vec<(PathBuf, String, Option<String>)> =
            sorted_entries(&under(root, "/sys/class/hwmon"))
                .into_iter()
                .filter_map(|dir| {
                    let name = read_trim(&dir.join("name"))?;
                    let device = device_identity(&dir);
                    Some((dir, name, device))
                })
                .collect();
        for (dir, name, device) in &chips {
            let shared = chips.iter().filter(|(_, n, _)| n == name).count() > 1;
            let prefix = match device {
                Some(dev) if shared || MULTI_INSTANCE.contains(&name.as_str()) => {
                    format!("{}-{}", chip_tag(name), instance_tag(dev))
                }
                Some(_) | None => chip_tag(name),
            };
            let mut temps: Vec<u32> = sorted_entries(dir)
                .iter()
                .filter_map(|p| {
                    numeric_suffix(p.file_name()?.to_str()?.strip_suffix("_input")?, "temp")
                })
                .collect();
            temps.sort_unstable();
            for n in temps {
                let input = format!("temp{n}_input");
                if cpu_input.as_deref() == Some(dir.join(&input).as_path()) {
                    continue;
                }
                list.push((
                    TempSensor {
                        id: format!("{prefix}-temp{n}"),
                        chip: name.clone(),
                        label: read_trim(&dir.join(format!("temp{n}_label")))
                            .filter(|l| !l.is_empty()),
                    },
                    Source::Hwmon {
                        chip: name.clone(),
                        device: device.clone(),
                        input,
                    },
                ));
            }
        }
        Sensors {
            root: root.to_path_buf(),
            list,
        }
    }

    pub fn list(&self) -> Vec<TempSensor> {
        self.list.iter().map(|(s, _)| s.clone()).collect()
    }

    /// The temperature of `id` in °C now; `None` if unknown or unreadable. The hwmon
    /// directory is found again on every read (renumbering-safe).
    pub fn read(&self, id: &str) -> Option<f32> {
        let (_, source) = self.list.iter().find(|(s, _)| s.id == id)?;
        match source {
            Source::Cpu => read_celsius(&tctl_input(&cpu_hwmon_dir(&self.root)?)?),
            Source::Hwmon {
                chip,
                device,
                input,
            } => {
                let dir = sorted_entries(&under(&self.root, "/sys/class/hwmon"))
                    .into_iter()
                    .find(|d| {
                        read_trim(&d.join("name")).as_deref() == Some(chip.as_str())
                            && device_identity(d) == *device
                    })?;
                read_celsius(&dir.join(input))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn put(path: &Path, text: &str) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)
    }

    /// One hwmon device at `devpath` (under /sys/devices) with `(n, label, millidegrees)`.
    fn hwmon(
        root: &Path,
        hwmon: &str,
        name: &str,
        devpath: &str,
        temps: &[(u32, Option<&str>, i64)],
    ) -> io::Result<()> {
        let dir = root.join("sys/class/hwmon").join(hwmon);
        let dev = root.join("sys/devices").join(devpath);
        std::fs::create_dir_all(&dev)?;
        put(&dir.join("name"), &format!("{name}\n"))?;
        std::os::unix::fs::symlink(&dev, dir.join("device"))?;
        for (n, label, milli) in temps {
            put(&dir.join(format!("temp{n}_input")), &format!("{milli}\n"))?;
            if let Some(l) = label {
                put(&dir.join(format!("temp{n}_label")), &format!("{l}\n"))?;
            }
        }
        Ok(())
    }

    /// The target machine's temperature chips, hwmon-numbered per `order` and with the
    /// NVMe class devices named per `nvme_names` (both vary between boots).
    fn machine(root: &Path, order: [&str; 6], nvme_names: [&str; 2]) -> io::Result<()> {
        let [k10, nct, spd0, spd1, nv0, nv1] = order;
        hwmon(
            root,
            k10,
            "k10temp",
            "pci0000:00/0000:00:18.3",
            &[(1, Some("Tctl"), 61_250), (3, Some("Tccd1"), 47_250)],
        )?;
        hwmon(
            root,
            nct,
            "nct6799",
            "platform/nct6775.656",
            &[(1, Some("SYSTIN"), 31_000), (2, Some("CPUTIN"), 33_500)],
        )?;
        hwmon(
            root,
            spd0,
            "spd5118",
            "pci0000:00/0000:00:14.0/i2c-0/0-0050",
            &[(1, None, 32_750)],
        )?;
        hwmon(
            root,
            spd1,
            "spd5118",
            "pci0000:00/0000:00:14.0/i2c-0/0-0052",
            &[(1, None, 34_000)],
        )?;
        let [a, b] = nvme_names;
        hwmon(
            root,
            nv0,
            "nvme",
            &format!("pci0000:00/0000:00:01.2/0000:02:00.0/nvme/{a}"),
            &[(1, Some("Composite"), 31_850)],
        )?;
        hwmon(
            root,
            nv1,
            "nvme",
            &format!("pci0000:00/0000:00:02.1/0000:0c:00.0/nvme/{b}"),
            &[(1, Some("Composite"), 33_850)],
        )
    }

    fn snapshot(s: &Sensors) -> Vec<(String, Option<String>, Option<f32>)> {
        s.list()
            .into_iter()
            .map(|t| {
                let v = s.read(&t.id);
                (t.id, t.label, v)
            })
            .collect()
    }

    #[test]
    fn ids_are_stable_across_renumbering_and_probe_order() -> io::Result<()> {
        let first = tempfile::tempdir()?;
        machine(
            first.path(),
            ["hwmon1", "hwmon2", "hwmon3", "hwmon4", "hwmon5", "hwmon6"],
            ["nvme0", "nvme1"],
        )?;
        let second = tempfile::tempdir()?;
        machine(
            second.path(),
            ["hwmon6", "hwmon0", "hwmon4", "hwmon2", "hwmon3", "hwmon5"],
            ["nvme1", "nvme0"],
        )?;

        let a = snapshot(&Sensors::discover(first.path()));
        let mut b = snapshot(&Sensors::discover(second.path()));
        let mut sorted_a = a.clone();
        sorted_a.sort_by(|x, y| x.0.cmp(&y.0));
        b.sort_by(|x, y| x.0.cmp(&y.0));
        assert_eq!(sorted_a, b, "same ids, labels and values after renumbering");

        let ids: Vec<&str> = a.iter().map(|(id, _, _)| id.as_str()).collect();
        assert_eq!(ids[0], "cpu");
        for want in [
            "k10temp-temp3",
            "nct6799-temp2",
            "spd5118-0-0050-temp1",
            "spd5118-0-0052-temp1",
            "nvme-0000-02-00-0-temp1",
            "nvme-0000-0c-00-0-temp1",
        ] {
            assert!(ids.contains(&want), "{want} in {ids:?}");
        }
        assert!(
            !ids.contains(&"k10temp-temp1"),
            "Tctl is `cpu`, not listed twice"
        );
        assert_eq!(a[0].2, Some(61.25));
        Ok(())
    }
}
