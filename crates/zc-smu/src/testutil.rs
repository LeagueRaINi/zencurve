//! Test topologies built in memory.

use zc_core::{CoreId, CoreInfo, CpuId, Topology};
use zc_hw::{Codename, HwCore, HwTopology};

/// `cores`: `(kernel core id, CCD)` in BIOS order; core k gets CPUs k and k+n.
pub(crate) fn hw_topology(codename: Codename, cores: &[(u32, u8)], all_online: bool) -> HwTopology {
    let n = u32::try_from(cores.len()).unwrap_or(0);
    let mut infos = Vec::new();
    let mut hw = Vec::new();
    for (k, &(os, ccd)) in (0u16..).zip(cores) {
        let id = CoreId(k);
        infos.push(CoreInfo {
            id,
            cpus: vec![CpuId(u32::from(k)), CpuId(u32::from(k) + n)],
            ccd,
            ccx: 0,
            max_mhz: None,
        });
        hw.push(HwCore {
            id,
            os_core_id: os,
            package: 0,
            l3_id: Some(u32::from(ccd)),
            l3_kib: Some(32768),
        });
    }
    HwTopology {
        topology: Topology {
            cpu_model: format!("test {codename}"),
            family: 0,
            model: 0,
            generation: codename.generation(),
            cores: infos,
            x3d_ccds: vec![],
        },
        codename: Some(codename),
        vendor: "AuthenticAMD".into(),
        stepping: 0,
        cores: hw,
        all_online,
        // k10temp sees exactly the CCDs the topology uses.
        physical_ccds: Some(cores.iter().map(|&(_, ccd)| ccd).collect()),
    }
}
