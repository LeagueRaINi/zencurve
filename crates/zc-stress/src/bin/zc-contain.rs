//! Containment helper: `zc-contain <lane-cgroup-dir> <parent-pid> -- <program> [args...]`.
//! Joins the lane cgroup, then becomes the stress payload. See
//! `zc_stress::containment::helper_main`.

fn main() {
    std::process::exit(zc_stress::containment::helper_main(
        std::env::args_os().skip(1),
    ));
}
