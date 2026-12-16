//! Controller isolation (DESIGN.md I4): the daemon lives in `<own cgroup>/ctl`, stress
//! payloads under `<own cgroup>/test`, and during a test `ctl`'s cpuset excludes every CPU
//! of every stressed core. The machine's console (`zencurve-console.service`) gets the
//! same CPUs as `ctl`.

use std::fs;
use std::path::{Path, PathBuf};

use zc_core::CpuId;
use zc_stress::containment::{cpu_list, parse_cpu_ranges};

pub const CGROUP_MOUNT: &str = "/sys/fs/cgroup";

/// Units outside the daemon's cgroup that are kept off the cores under test like the
/// daemon: the machine's console. systemd owns their cgroups, so their cpuset goes through
/// it (`AllowedCPUs=`, until the next boot; a restarted console keeps it).
const FENCED_UNITS: &[&str] = &["zencurve-console.service"];

/// The unified-hierarchy (`0::`) path of `/proc/self/cgroup` content. A path that already
/// ends in `/ctl` (the daemon re-entered its own controller cgroup) maps back to the unit's
/// cgroup. `None` for the root cgroup or no cgroup v2 entry.
pub fn own_cgroup(proc_self_cgroup: &str) -> Option<String> {
    let path = proc_self_cgroup
        .lines()
        .find_map(|l| l.trim_end().strip_prefix("0::"))?
        .trim();
    let path = path.strip_suffix("/ctl").unwrap_or(path);
    let path = path.trim_end_matches('/');
    (path.starts_with('/') && path.len() > 1 && !path.contains("/../")).then(|| path.to_owned())
}

/// `parent_effective` (a cpuset list such as `0-15`) minus `stressed`, as a cpuset list.
/// `None` when nothing is left: every CPU is under test and the controller has nowhere
/// else to run.
pub fn ctl_cpus(parent_effective: &str, stressed: &[CpuId]) -> Option<String> {
    let mut cpus = parse_cpu_ranges(parent_effective);
    for c in stressed {
        cpus.remove(&c.0);
    }
    if cpus.is_empty() {
        return None;
    }
    Some(cpu_list(&cpus.into_iter().map(CpuId).collect::<Vec<_>>()))
}

/// The controller's cgroup layout, set up and in force.
#[derive(Debug, Clone)]
pub struct Isolation {
    /// `<mount>/<own cgroup>`.
    pub unit: PathBuf,
    /// The CPUs the unit may use (its `cpuset.cpus.effective` at startup).
    pub all_cpus: String,
}

impl Isolation {
    pub fn ctl(&self) -> PathBuf {
        self.unit.join("ctl")
    }

    pub fn test_root(&self) -> PathBuf {
        self.unit.join("test")
    }

    /// Moves this process (all threads) into `<own>/ctl`, then enables cpuset for the
    /// subtree (cgroup v2 forbids controllers in a cgroup that holds processes, so the
    /// move comes first) and creates `<own>/test`.
    pub fn setup(mount: &Path, proc_self_cgroup: &str) -> Result<Isolation, String> {
        let rel = own_cgroup(proc_self_cgroup).ok_or_else(|| {
            "the daemon is not in a delegated cgroup (run it as zencurved.service with Delegate=yes)"
                .to_owned()
        })?;
        let unit = mount.join(rel.trim_start_matches('/'));
        let controllers = fs::read_to_string(unit.join("cgroup.controllers"))
            .map_err(|e| format!("{}: {e}", unit.join("cgroup.controllers").display()))?;
        if !controllers.split_whitespace().any(|c| c == "cpuset") {
            return Err(format!(
                "cpuset is not delegated to {} (controllers: {})",
                unit.display(),
                controllers.trim()
            ));
        }
        let ctl = unit.join("ctl");
        mkdir(&ctl)?;
        write(&ctl.join("cgroup.procs"), &std::process::id().to_string())?;
        let control = unit.join("cgroup.subtree_control");
        let current =
            fs::read_to_string(&control).map_err(|e| format!("{}: {e}", control.display()))?;
        if !current.split_whitespace().any(|c| c == "cpuset") {
            write(&control, "+cpuset")?;
        }
        mkdir(&unit.join("test"))?;
        let all_cpus = fs::read_to_string(unit.join("cpuset.cpus.effective"))
            .map_err(|e| format!("{}: {e}", unit.join("cpuset.cpus.effective").display()))?
            .trim()
            .to_owned();
        if all_cpus.is_empty() {
            return Err(format!("{} has no effective CPUs", unit.display()));
        }
        let iso = Isolation { unit, all_cpus };
        iso.restore()?;
        Ok(iso)
    }

    /// `ctl` := every CPU of the unit minus `stressed`. When nothing would be left (every
    /// core under test) `ctl` keeps every CPU: an empty cpuset would mean "inherit".
    pub fn exclude(&self, stressed: &[CpuId]) -> Result<(), String> {
        match ctl_cpus(&self.all_cpus, stressed) {
            Some(list) => {
                write(&self.ctl().join("cpuset.cpus"), &list)?;
                fence_units(&list);
                Ok(())
            }
            None => {
                tracing::warn!("every CPU is under test: the controller shares them");
                self.restore()
            }
        }
    }

    /// `ctl` := every CPU of the unit.
    pub fn restore(&self) -> Result<(), String> {
        write(&self.ctl().join("cpuset.cpus"), &self.all_cpus)?;
        fence_units("");
        Ok(())
    }
}

/// `FENCED_UNITS` := `cpus` (a cpuset list; empty: every CPU). A failure is logged: the
/// fence that keeps the judge off the cores under test is `ctl`'s.
fn fence_units(cpus: &str) {
    for unit in FENCED_UNITS {
        let out = std::process::Command::new("systemctl")
            .args(["set-property", "--runtime", unit])
            .arg(format!("AllowedCPUs={cpus}"))
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => tracing::warn!(
                "{unit}: AllowedCPUs={cpus}: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ),
            Err(e) => tracing::warn!("{unit}: AllowedCPUs={cpus}: systemctl: {e}"),
        }
    }
}

fn mkdir(path: &Path) -> Result<(), String> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("creating {}: {e}", path.display())),
    }
}

fn write(path: &Path, value: &str) -> Result<(), String> {
    fs::write(path, value).map_err(|e| format!("writing {value:?} to {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_cgroup_is_the_unified_entry_of_the_unit() {
        let hybrid = "12:cpuset:/\n1:name=systemd:/zencurve.slice/zencurved.service\n0::/zencurve.slice/zencurved.service\n";
        assert_eq!(
            own_cgroup(hybrid).as_deref(),
            Some("/zencurve.slice/zencurved.service")
        );
        assert_eq!(
            own_cgroup("0::/zencurve.slice/zencurved.service/ctl\n").as_deref(),
            Some("/zencurve.slice/zencurved.service")
        );
        assert_eq!(own_cgroup("0::/\n"), None);
        assert_eq!(own_cgroup("1:name=systemd:/foo\n"), None);
        assert_eq!(own_cgroup(""), None);
    }

    #[test]
    fn ctl_cpuset_excludes_every_stressed_cpu() {
        let stressed = [CpuId(3), CpuId(11), CpuId(5), CpuId(13)];
        assert_eq!(
            ctl_cpus("0-15", &stressed).as_deref(),
            Some("0,1,2,4,6,7,8,9,10,12,14,15")
        );
        assert_eq!(
            ctl_cpus("0-3,8-11", &[CpuId(0), CpuId(8)]).as_deref(),
            Some("1,2,3,9,10,11")
        );
        let all: Vec<CpuId> = (0..16).map(CpuId).collect();
        assert_eq!(ctl_cpus("0-15", &all), None);
    }
}
